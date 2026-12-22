use std::{
    collections::{HashMap, HashSet, VecDeque},
    net::ToSocketAddrs,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use azalea::{
    BlockPos, Client, ClientBuilder, DefaultPlugins, Event, JoinOpts, SprintDirection, Vec3,
    WalkDirection,
    app::PluginGroup,
    auto_respawn::AutoRespawnPlugin,
    auto_tool::AutoToolClientExt,
    bot::{BotClientExt, DefaultBotPlugins},
    container::{ContainerHandleRef, WaitingForInventoryOpen},
    core::direction::Direction,
    ecs::query::{With, Without},
    entity::{
        Dead, EntityKindComponent, LookDirection, Position,
        inventory::Inventory,
        metadata::{
            AbstractLiving, AbstractMonster, ArmorStand, CustomName as EntityCustomName, Health,
            Player as EntityPlayer, Text as EntityText,
        },
    },
    interact::{BlockStatePredictionHandler, SwingArmEvent},
    mining::StopMiningBlockEvent,
    inventory::{
        ItemStack,
        components::{CustomName, Damage, ItemName, Lore, MaxDamage, Tool, Weapon},
        operations::{SwapClick, ThrowClick},
    },
    packet::game::SendGamePacketEvent,
    pathfinder::{
        PathfinderClientExt, PathfinderOpts,
        astar::PathfinderTimeout,
        goals::{BlockPosGoal, RadiusGoal, XZGoal},
    },
    prelude::*,
    registry::builtin::BlockKind,
    protocol::{
        common::client_information::ClientInformation,
        connect::Proxy,
        packets::game::{
            ClientboundGamePacket, ServerboundUseItem, c_set_player_team::Method as TeamMethod,
            s_client_command::{Action as ClientCommandAction, ServerboundClientCommand},
            s_interact::InteractionHand,
            s_player_action::{Action as PlayerActionKind, ServerboundPlayerAction},
        },
    },
};
use chrono::Local;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use socks5_impl::protocol::UserKey;
use tokio::{sync::broadcast, task::JoinHandle, time::sleep};

const STORE_FILE: &str = "luckyvn-manager.json";
const MAX_LOGS: usize = 600;

// ============================================================================
// PERSISTENT MODELS (ACCOUNTS, MAPS, GLOBAL SETTINGS)
// ============================================================================

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
pub struct Coord {
    pub x: f64,
    pub y: f64,
    pub z: f64,
}

impl Coord {
    pub const fn new(x: f64, y: f64, z: f64) -> Self {
        Self { x, y, z }
    }

    pub fn to_vec3(self) -> Vec3 {
        Vec3::new(self.x, self.y, self.z)
    }

    pub fn to_block_pos(self) -> BlockPos {
        BlockPos::new(
            self.x.floor() as i32,
            self.y.floor() as i32,
            self.z.floor() as i32,
        )
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MapConfig {
    #[serde(default)]
    pub uid: String,
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub purpose: String,
    #[serde(default = "default_map_mode")]
    pub mode: String, // "mine" | "farm" | "afk" | "lobby" | "stand"
    #[serde(default = "default_map_route_mode")]
    pub route_mode: String, // "far" (Map 6/8 reverse portal) | "normal" (direct warp)
    pub warp_slot: usize,
    #[serde(default)]
    pub waypoints: Vec<Coord>,
    #[serde(default)]
    pub entrance_position: Option<Coord>,
    pub mine_position: Coord,
    #[serde(default, skip_serializing)]
    pub nuker: Option<serde_json::Value>,
    #[serde(default = "default_true")]
    pub released: bool,
}

impl MapConfig {
    pub fn nuker_target_coord(&self) -> Coord {
        self.mine_position
    }
}

fn find_map<'a>(maps: &'a [MapConfig], key: &str) -> Option<&'a MapConfig> {
    maps.iter()
        .find(|m| !m.uid.is_empty() && m.uid == key)
        .or_else(|| maps.iter().find(|m| m.id == key))
}

fn default_map_mode() -> String {
    "mine".to_string()
}

fn default_map_route_mode() -> String {
    "far".to_string()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AccountConfig {
    pub id: String,
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default = "default_map_id")]
    pub map_id: String,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub proxy: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default = "default_true")]
    pub auto_reconnect: bool,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub farm_mode: bool,
    #[serde(default)]
    pub nuker_mode: bool,
    #[serde(default)]
    pub auto_prestige: bool,
    #[serde(default = "default_true")]
    pub auto_pv_deposit: bool,
}

fn default_map_id() -> String {
    "map8".to_string()
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FarmSettings {
    #[serde(default = "default_farm_range")]
    pub attack_range: f64,
    #[serde(default = "default_farm_aps")]
    pub attacks_per_sec: f64,
    #[serde(default = "default_true")]
    pub use_attack_cooldown: bool,
    #[serde(default = "default_true")]
    pub auto_equip_weapon: bool,
    #[serde(default = "default_true")]
    pub look_at_target: bool,
    #[serde(default = "default_farm_target_mode")]
    pub target_mode: String, // "all_mobs" | "hostile" | "players_only" | "custom"
    #[serde(default)]
    pub target_filter: String,
    #[serde(default)]
    pub attack_players: bool,
    #[serde(default = "default_true")]
    pub ignore_own_accounts: bool,
    #[serde(default = "default_farm_max_targets")]
    pub max_targets_per_tick: usize,
    #[serde(default = "default_farm_priority")]
    pub priority: String, // "nearest" | "lowest_hp"
    #[serde(default)]
    pub auto_chase: bool,
    #[serde(default = "default_farm_chase_range")]
    pub chase_range: f64,
    #[serde(default = "default_true")]
    pub boss_auto_chase: bool,
    #[serde(default = "default_boss_chase_range")]
    pub boss_chase_range: f64,
    #[serde(default = "default_true")]
    pub dungeon_auto_chase: bool,
    #[serde(default = "default_dungeon_chase_range")]
    pub dungeon_chase_range: f64,
    #[serde(default)]
    pub auto_skill: bool,
    #[serde(default = "default_farm_skill_cooldown")]
    pub skill_cooldown_secs: f64,
    #[serde(default = "default_farm_skill_range")]
    pub skill_range: f64,
}

fn default_farm_range() -> f64 {
    4.2
}
fn default_farm_aps() -> f64 {
    3.0
}
fn default_farm_target_mode() -> String {
    "all_mobs".to_string()
}
fn default_farm_max_targets() -> usize {
    1
}
fn default_farm_priority() -> String {
    "nearest".to_string()
}
fn default_farm_chase_range() -> f64 {
    12.0
}
fn default_boss_chase_range() -> f64 {
    36.0
}
fn default_dungeon_chase_range() -> f64 {
    28.0
}
fn default_farm_skill_cooldown() -> f64 {
    12.0
}
fn default_farm_skill_range() -> f64 {
    12.0
}

impl Default for FarmSettings {
    fn default() -> Self {
        Self {
            attack_range: default_farm_range(),
            attacks_per_sec: default_farm_aps(),
            use_attack_cooldown: true,
            auto_equip_weapon: true,
            look_at_target: true,
            target_mode: default_farm_target_mode(),
            target_filter: String::new(),
            attack_players: false,
            ignore_own_accounts: true,
            max_targets_per_tick: default_farm_max_targets(),
            priority: default_farm_priority(),
            auto_chase: false,
            chase_range: default_farm_chase_range(),
            boss_auto_chase: true,
            boss_chase_range: default_boss_chase_range(),
            dungeon_auto_chase: true,
            dungeon_chase_range: default_dungeon_chase_range(),
            auto_skill: false,
            skill_cooldown_secs: default_farm_skill_cooldown(),
            skill_range: default_farm_skill_range(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MineSettings {
    #[serde(default = "default_true")]
    pub auto_tool: bool,
    #[serde(default)]
    pub nuker_enabled: bool,
    #[serde(default)]
    pub nuker_use_custom_pos: bool,
    #[serde(default = "default_nuker_pos")]
    pub nuker_pos: Coord,
    #[serde(default = "default_nuker_range")]
    pub nuker_range: f64,
    #[serde(default = "default_nuker_delay_ms")]
    pub nuker_delay_ms: u64,
    #[serde(default = "default_nuker_max_blocks")]
    pub nuker_max_blocks: u8,
    #[serde(default = "default_nuker_sort_mode")]
    pub nuker_sort_mode: String, // "closest" | "top_down" | "furthest"
    #[serde(default)]
    pub nuker_look_at_block: bool,
    #[serde(default = "default_true")]
    pub nuker_fallback_autoclick: bool,
    #[serde(default = "default_nuker_filter_mode")]
    pub nuker_filter_mode: String, // "all" | "whitelist" | "blacklist"
    #[serde(default)]
    pub nuker_filter_blocks: String,
}

fn default_nuker_pos() -> Coord {
    Coord::new(0.5, 64.0, 0.5)
}
fn default_nuker_range() -> f64 {
    4.5
}
fn default_nuker_delay_ms() -> u64 {
    50
}
fn default_nuker_max_blocks() -> u8 {
    4
}
fn default_nuker_sort_mode() -> String {
    "closest".to_string()
}
fn default_nuker_filter_mode() -> String {
    "all".to_string()
}

impl Default for MineSettings {
    fn default() -> Self {
        Self {
            auto_tool: true,
            nuker_enabled: false,
            nuker_use_custom_pos: false,
            nuker_pos: default_nuker_pos(),
            nuker_range: default_nuker_range(),
            nuker_delay_ms: default_nuker_delay_ms(),
            nuker_max_blocks: default_nuker_max_blocks(),
            nuker_sort_mode: default_nuker_sort_mode(),
            nuker_look_at_block: false,
            nuker_fallback_autoclick: true,
            nuker_filter_mode: default_nuker_filter_mode(),
            nuker_filter_blocks: String::new(),
        }
    }
}

fn effective_target_coord(acc: &AccountConfig, map: &MapConfig) -> Coord {
    if map.mode == "mine" && acc.nuker_mode {
        map.nuker_target_coord()
    } else {
        map.mine_position
    }
}

/// Returns the expected target coordinate for the current bot phase:
/// - In `"farming"` (including when Nuker finished its sweep and returned to the map's
///   default spot to `/autoclick` while waiting for Nuker blocks to refresh), the target is
///   always `map.mine_position`.
/// - In all other mine phases when `nuker_mode` is enabled, the target is `map.nuker_target_coord()`.
fn effective_target_coord_for_phase(acc: &AccountConfig, map: &MapConfig, phase: &str) -> Coord {
    if map.mode == "mine" && acc.nuker_mode && phase != "farming" {
        map.nuker_target_coord()
    } else {
        map.mine_position
    }
}

/// Minimum view distance needed so the map's Nuker chunk stays loaded while `/autoclick`ing
/// at `map.mine_position`, enabling instant real-time detection when Nuker blocks refresh.
fn nuker_watch_min_view_dist(acc: &AccountConfig, map: &MapConfig) -> u8 {
    if !acc.nuker_mode || map.mode != "mine" {
        return 2;
    }
    let a = map.mine_position.to_vec3();
    let b = map.nuker_target_coord().to_vec3();
    let horiz = ((a.x - b.x).powi(2) + (a.z - b.z).powi(2)).sqrt();
    if horiz <= 112.0 {
        ((horiz / 16.0).ceil() as u8 + 2).clamp(2, 8)
    } else {
        2
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TaskSettings {
    #[serde(default = "default_guild_pos")]
    pub guild_pos: Coord,
    #[serde(default = "default_guild_yaw")]
    pub guild_yaw: f32,
    #[serde(default = "default_guild_pitch")]
    pub guild_pitch: f32,
    #[serde(default = "default_guild_after")]
    pub guild_after_complete: String, // deprecated
    #[serde(default = "default_guild_scope")]
    pub guild_scope: String, // "personal" | "shared" | "server"
    #[serde(default = "default_true")]
    pub guild_reroll_kill_mob: bool,
    #[serde(default = "default_true")]
    pub guild_reroll_mine: bool,
    #[serde(default = "default_enchant_stand_pos")]
    pub enchant_stand_pos: Coord,
    #[serde(default = "default_enchant_yaw")]
    pub enchant_yaw: f32,
    #[serde(default = "default_enchant_pitch")]
    pub enchant_pitch: f32,
    #[serde(default = "default_enchant_table_pos")]
    pub enchant_table_pos: Coord,
    #[serde(default = "default_roll_delay_ms")]
    pub enchant_roll_delay_ms: u64,
    #[serde(default = "default_max_rolls")]
    pub enchant_max_rolls: usize,
    #[serde(default = "default_reforge_stand_pos")]
    pub reforge_stand_pos: Coord,
    #[serde(default = "default_reforge_yaw")]
    pub reforge_yaw: f32,
    #[serde(default = "default_reforge_pitch")]
    pub reforge_pitch: f32,
    #[serde(default = "default_reforge_target_pos")]
    pub reforge_target_pos: Coord,
    #[serde(default)]
    pub reforge_use_npc: bool,
    #[serde(default = "default_slot_22")]
    pub reforge_item_slot: usize,
    #[serde(default = "default_slot_40")]
    pub reforge_button_slot: usize,
    #[serde(default = "default_roll_delay_ms")]
    pub reforge_roll_delay_ms: u64,
    #[serde(default = "default_max_rolls")]
    pub reforge_max_rolls: usize,
}

fn default_guild_pos() -> Coord {
    Coord::new(10.7, 200.0, 9.5)
}
fn default_guild_yaw() -> f32 {
    -89.5
}
fn default_guild_pitch() -> f32 {
    9.3
}
fn default_guild_after() -> String {
    "none".to_string()
}
fn default_guild_scope() -> String {
    "personal".to_string()
}
fn default_enchant_stand_pos() -> Coord {
    Coord::new(107.6, 200.0, 57.6)
}
fn default_enchant_yaw() -> f32 {
    -92.8
}
fn default_enchant_pitch() -> f32 {
    32.1
}
fn default_enchant_table_pos() -> Coord {
    Coord::new(109.6, 200.7, 57.6)
}
fn default_reforge_stand_pos() -> Coord {
    Coord::new(22.3, 65.0, 32.5)
}
fn default_reforge_yaw() -> f32 {
    8.8
}
fn default_reforge_pitch() -> f32 {
    41.1
}
fn default_reforge_target_pos() -> Coord {
    Coord::new(22.0, 65.0, 34.0)
}
fn default_roll_delay_ms() -> u64 {
    100
}
fn default_max_rolls() -> usize {
    200
}
fn default_slot_22() -> usize {
    22
}
fn default_slot_40() -> usize {
    40
}

impl Default for TaskSettings {
    fn default() -> Self {
        Self {
            guild_pos: default_guild_pos(),
            guild_yaw: default_guild_yaw(),
            guild_pitch: default_guild_pitch(),
            guild_after_complete: default_guild_after(),
            guild_scope: default_guild_scope(),
            guild_reroll_kill_mob: true,
            guild_reroll_mine: true,
            enchant_stand_pos: default_enchant_stand_pos(),
            enchant_yaw: default_enchant_yaw(),
            enchant_pitch: default_enchant_pitch(),
            enchant_table_pos: default_enchant_table_pos(),
            enchant_roll_delay_ms: default_roll_delay_ms(),
            enchant_max_rolls: default_max_rolls(),
            reforge_stand_pos: default_reforge_stand_pos(),
            reforge_yaw: default_reforge_yaw(),
            reforge_pitch: default_reforge_pitch(),
            reforge_target_pos: default_reforge_target_pos(),
            reforge_use_npc: false,
            reforge_item_slot: default_slot_22(),
            reforge_button_slot: default_slot_40(),
            reforge_roll_delay_ms: default_roll_delay_ms(),
            reforge_max_rolls: default_max_rolls(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EnchantBookDto {
    pub slot: usize,
    pub name: String,
    pub item_id: String,
    pub properties: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct GuildMissionDto {
    pub slot_1based: usize,
    pub slot_0based: usize,
    pub category: String, // "shared" | "personal" | "server"
    pub title: String,
    pub item_id: String,
    pub lore: Vec<String>,
    pub task_kind: String, // "enchant" | "reforge" | "kill_mob" | "mine" | "online" | "other"
    pub progress_current: u32,
    pub progress_target: u32,
    pub completed: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct GuildActiveStatusDto {
    pub account_id: String,
    pub username: String,
    pub running: bool,
    pub scope: String, // "personal" | "shared" | "server"
    pub state: String, // "scanning" | "working" | "waiting_refresh" | "returning_npc"
    pub current_quest: Option<String>,
    pub current_kind: Option<String>,
    pub progress_current: u32,
    pub progress_target: u32,
    pub completed_quests: Vec<String>,
    pub completed_total: u32,
    #[serde(default)]
    pub stalled_quests: Vec<String>,
    pub status_text: String,
    pub next_check_secs: u64,
    pub updated_at: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct GuildScanDto {
    pub account_id: String,
    pub username: String,
    pub scanned_at: String,
    pub title: String,
    pub slots: Vec<Option<InventoryItemDto>>,
    pub shared: Option<GuildMissionDto>,
    pub personal: Vec<GuildMissionDto>,
    pub server: Option<GuildMissionDto>,
    pub reroll_cooldown_secs: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct EnchantActiveStatusDto {
    pub running: bool,
    pub rolls_done: usize,
    pub max_rolls: usize,
    pub target_enchants: Vec<String>,
    pub item_name: Option<String>,
    pub item_id: Option<String>,
    pub matched: bool,
    pub last_message: Option<String>,
    #[serde(default)]
    pub matched_detail: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct TasksSnapshotDto {
    pub guild_scans: Vec<GuildScanDto>,
    pub guild_active: HashMap<String, GuildActiveStatusDto>,
    pub enchant_catalog: Vec<EnchantBookDto>,
    pub enchant_table_slots: HashMap<String, Vec<Option<InventoryItemDto>>>,
    pub enchant_active: HashMap<String, EnchantActiveStatusDto>,
    pub reforge_catalog: Vec<EnchantBookDto>,
    pub reforge_table_slots: HashMap<String, Vec<Option<InventoryItemDto>>>,
    pub reforge_active: HashMap<String, EnchantActiveStatusDto>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct GuildRunReq {
    pub id: String,
    #[allow(dead_code)]
    #[serde(default)]
    pub after_complete: Option<String>,
    #[serde(default)]
    pub scope: Option<String>, // "personal" | "shared" | "server"
    #[serde(default)]
    pub auto_execute: bool,
}

#[derive(Clone, Debug, Deserialize)]
pub struct EnchantRunReq {
    pub id: String,
    pub item_source: String, // "inventory" | "hotbar" | "pv1".."pv4"
    pub item_slot: usize,
    #[serde(default)]
    pub target_enchants: Vec<String>,
    #[serde(default)]
    pub match_all: bool,
    #[serde(default)]
    pub max_rolls: Option<usize>,
    #[serde(default)]
    pub roll_delay_ms: Option<u64>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ReforgeRunReq {
    pub id: String,
    pub item_source: String, // "inventory" | "hotbar" | "pv1".."pv4"
    pub item_slot: usize,
    #[serde(default)]
    pub target_reforges: Vec<String>,
    #[serde(default)]
    pub max_rolls: Option<usize>,
    #[serde(default)]
    pub roll_delay_ms: Option<u64>,
}

fn default_hoisuc_interval_mins() -> u64 {
    30
}

fn default_chat_event_account_id() -> String {
    "__auto__".to_string()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GlobalSettings {
    pub host: String,
    pub port: u16,
    pub lobby_command: String,
    pub warp_command: String,
    pub autoclick_command: String,
    pub start_stagger_ms: u64,
    pub reconnect_delay_ms: u64,
    pub anti_afk_enabled: bool,
    pub anti_afk_interval_secs: u64,
    #[serde(default = "default_true")]
    pub auto_hoisuc_enabled: bool,
    #[serde(default = "default_hoisuc_interval_mins")]
    pub auto_hoisuc_interval_mins: u64,
    #[serde(default = "default_true")]
    pub anti_knockback_enabled: bool,
    pub watchdog_enabled: bool,
    pub watchdog_interval_secs: u64,
    pub watchdog_max_distance: f64,
    #[serde(default = "default_chat_event_account_id")]
    pub chat_event_account_id: String,
    #[serde(default)]
    pub farm: FarmSettings,
    #[serde(default)]
    pub mine: MineSettings,
    #[serde(default)]
    pub tasks: TaskSettings,
}

impl Default for GlobalSettings {
    fn default() -> Self {
        Self {
            host: "mc.luckyvn.com".to_string(),
            port: 25565,
            lobby_command: "/boxmining".to_string(),
            warp_command: "/warps".to_string(),
            autoclick_command: "/autoclick".to_string(),
            start_stagger_ms: 1500,
            reconnect_delay_ms: 6000,
            anti_afk_enabled: true,
            anti_afk_interval_secs: 25,
            auto_hoisuc_enabled: true,
            auto_hoisuc_interval_mins: 30,
            anti_knockback_enabled: true,
            watchdog_enabled: true,
            watchdog_interval_secs: 10,
            watchdog_max_distance: 6.0,
            chat_event_account_id: default_chat_event_account_id(),
            farm: FarmSettings::default(),
            mine: MineSettings::default(),
            tasks: TaskSettings::default(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ManagerStore {
    #[serde(skip)]
    pub path: PathBuf,
    pub settings: GlobalSettings,
    pub maps: Vec<MapConfig>,
    pub accounts: Vec<AccountConfig>,
    #[serde(default)]
    pub enchant_catalog: Vec<EnchantBookDto>,
    #[serde(default)]
    pub reforge_catalog: Vec<EnchantBookDto>,
}

fn mk_default_map(
    id: &str,
    name: &str,
    mode: &str,
    warp_slot: usize,
    x: f64,
    y: f64,
    z: f64,
    released: bool,
) -> MapConfig {
    MapConfig {
        uid: id.to_string(),
        id: id.to_string(),
        name: name.to_string(),
        purpose: String::new(),
        mode: mode.to_string(),
        route_mode: default_map_route_mode(),
        warp_slot,
        waypoints: vec![],
        entrance_position: None,
        mine_position: Coord::new(x, y, z),
        nuker: None,
        released,
    }
}

pub const SANH_COORD: Coord = Coord {
    x: 0.490,
    y: 201.0,
    z: 0.523,
};
pub const SANH_SPAWN_COORD: Coord = Coord {
    x: 0.5,
    y: 201.0,
    z: 0.5,
};

pub fn default_sanh_map() -> MapConfig {
    MapConfig {
        uid: "sanh".to_string(),
        id: "sanh".to_string(),
        name: "Sảnh".to_string(),
        purpose: "Đứng yên tại Sảnh".to_string(),
        mode: "lobby".to_string(),
        route_mode: "normal".to_string(),
        warp_slot: 10,
        waypoints: vec![],
        entrance_position: None,
        mine_position: SANH_COORD,
        nuker: None,
        released: true,
    }
}

pub fn default_afk_map() -> MapConfig {
    MapConfig {
        uid: "afk".to_string(),
        id: "afk".to_string(),
        name: "AFK".to_string(),
        purpose: "Khu AFK".to_string(),
        mode: "afk".to_string(),
        route_mode: "normal".to_string(),
        warp_slot: 99,
        waypoints: vec![],
        entrance_position: Some(Coord::new(0.6, 200.0, 17.0)),
        mine_position: Coord::new(5023.3, 49.0, 5000.0),
        nuker: None,
        released: true,
    }
}

pub fn default_maps() -> Vec<MapConfig> {
    vec![
        // BoxMining Lobby / Spawn (stand still at 0.490 201 0.523 right after /boxmining)
        default_sanh_map(),
        // Row 2 (0-based): border #9, Maps 1–7 at slots 10..=16, border #17
        mk_default_map("map1", "Map 1 – Spawn", "mine", 10, 35.4, 200.0, -36.4, true),
        mk_default_map("map2", "Map 2 – Nether", "mine", 11, 22.4, 65.0, -0.4, true),
        mk_default_map("map3", "Map 3 – End", "mine", 12, 42.5, 60.0, 2.6, true),
        mk_default_map("map4", "Map 4 – Heaven", "mine", 13, 28.5, 61.0, 47.4, true),
        mk_default_map("map5", "Map 5 – Ranch", "mine", 14, 0.5, 64.0, 0.5, true),
        mk_default_map("map6", "Map 6 – Ocean", "mine", 15, 152.51, 105.0, -103.49, true),
        mk_default_map("map7", "Map 7 – Acid", "mine", 16, 22.6, 65.0, 20.7, true),
        // Row 3 (0-based): border #18, Maps 8–14 at slots 19..=25, border #26
        mk_default_map("map8", "Map 8 – Steampunk", "mine", 19, 114.62, 122.0, 145.7, true),
        mk_default_map("map9", "Map 9 – Sakura Forest", "mine", 20, -11.6, 63.0, -13.4, true),
        mk_default_map("map10", "Map 10 – Wild West", "mine", 21, -28.6, 64.0, 8.4, true),
        mk_default_map("map11", "Map 11 – Pixel Grove", "mine", 22, 2020.4, 12.0, 694.2, true),
        mk_default_map("map12", "Map 12 – Planet X", "mine", 23, 0.5, 64.0, 0.5, true),
        mk_default_map("map13", "Map 13 – Chưa ra mắt", "mine", 24, 0.5, 64.0, 0.5, false),
        mk_default_map("map14", "Map 14 – Chưa ra mắt", "mine", 25, 0.5, 64.0, 0.5, false),
        // Row 4 (0-based): border #27, Maps 15–21 at slots 28..=34, border #35
        mk_default_map("map15", "Map 15 – Chưa ra mắt", "mine", 28, 0.5, 64.0, 0.5, false),
        mk_default_map("map16", "Map 16 – Chưa ra mắt", "mine", 29, 0.5, 64.0, 0.5, false),
        mk_default_map("map17", "Map 17 – Chưa ra mắt", "mine", 30, 0.5, 64.0, 0.5, false),
        mk_default_map("map18", "Map 18 – Chưa ra mắt", "mine", 31, 0.5, 64.0, 0.5, false),
        mk_default_map("map19", "Map 19 – Chưa ra mắt", "mine", 32, 0.5, 64.0, 0.5, false),
        mk_default_map("map20", "Map 20 – Chưa ra mắt", "mine", 33, 0.5, 64.0, 0.5, false),
        mk_default_map("map21", "Map 21 – Chưa ra mắt", "mine", 34, 0.5, 64.0, 0.5, false),
        // Separate AFK area (walk into entrance portal -> teleport -> AFK spot)
        default_afk_map(),
    ]
}

impl Default for ManagerStore {
    fn default() -> Self {
        Self {
            path: Self::store_path(),
            settings: GlobalSettings::default(),
            maps: default_maps(),
            accounts: Vec::new(),
            enchant_catalog: Vec::new(),
            reforge_catalog: Vec::new(),
        }
    }
}

impl ManagerStore {
    pub fn store_path() -> PathBuf {
        if let Ok(dir) = std::env::var("DATA_DIR") {
            let trimmed = dir.trim();
            if !trimmed.is_empty() {
                let p = PathBuf::from(trimmed);
                let _ = std::fs::create_dir_all(&p);
                return p.join(STORE_FILE);
            }
        }
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join(STORE_FILE)))
            .unwrap_or_else(|| PathBuf::from(STORE_FILE))
    }

    pub fn load_or_default_at(path: PathBuf) -> Self {
        if let Ok(raw) = std::fs::read_to_string(&path)
            && let Ok(mut store) = serde_json::from_str::<ManagerStore>(&raw)
        {
            store.path = path;
            // Auto-upgrade legacy 2-map store or off-by-one (1-based) warp slots to centered 9x5 (0-based 10-16, 19-25, 28-34)
            let has_one_based_slots = store
                .maps
                .iter()
                .any(|m| m.uid == "map1" && m.warp_slot == 11);
            let needs_upgrade = has_one_based_slots
                || store.maps.len() < 21
                || !store.maps.iter().any(|m| m.id == "map12")
                || !store.maps.iter().any(|m| m.id == "map21");
            if needs_upgrade {
                let mut upgraded = default_maps();
                for new_m in &mut upgraded {
                    if let Some(old_m) = store.maps.iter().find(|m| m.id == new_m.id) {
                        new_m.mine_position = old_m.mine_position;
                        new_m.waypoints = old_m.waypoints.clone();
                        new_m.nuker = None;
                        if old_m.entrance_position.is_some() {
                            new_m.entrance_position = old_m.entrance_position;
                        }
                    }
                }
                for old_m in &store.maps {
                    if !upgraded.iter().any(|m| m.id == old_m.id) {
                        upgraded.push(old_m.clone());
                    }
                }
                store.maps = upgraded;
                if store.settings.warp_command == "/warp" {
                    store.settings.warp_command = "/warps".to_string();
                }
                let _ = store.save();
            }
            if store.settings.warp_command.trim() == "/warp" {
                store.settings.warp_command = "/warps".to_string();
                let _ = store.save();
            }
            // Ensure Sảnh & separate AFK maps exist and every map has a unique internal uid
            let mut dirty = false;
            if !store
                .maps
                .iter()
                .any(|m| m.uid == "sanh" || m.id.eq_ignore_ascii_case("sanh"))
            {
                store.maps.insert(0, default_sanh_map());
                dirty = true;
            }
            if !store
                .maps
                .iter()
                .any(|m| m.uid == "afk" || m.id.eq_ignore_ascii_case("afk"))
            {
                store.maps.push(default_afk_map());
                dirty = true;
            }
            let mut seen_uids = std::collections::HashSet::new();
            for (idx, m) in store.maps.iter_mut().enumerate() {
                if m.uid.trim().is_empty() || !seen_uids.insert(m.uid.clone()) {
                    let candidate = if !seen_uids.contains(&m.id) {
                        m.id.clone()
                    } else {
                        format!("{}_{}", m.id, idx + 1)
                    };
                    seen_uids.insert(candidate.clone());
                    m.uid = candidate;
                    dirty = true;
                }
                if m.nuker.take().is_some() {
                    dirty = true;
                }
            }
            // Auto-migrate legacy built-in Map 1 mode ("lobby" -> "mine") and placeholder default coordinates
            let defaults = default_maps();
            for m in &mut store.maps {
                if m.uid != m.id {
                    continue;
                }
                if m.id == "sanh" && m.warp_slot == 0 {
                    m.warp_slot = 10;
                    dirty = true;
                }
                if m.id == "map1" && m.mode == "lobby" {
                    m.mode = "mine".to_string();
                    dirty = true;
                }
                if m.id == "map5" {
                    continue;
                }
                let p = m.mine_position;
                let is_legacy_default = ((p.x == 0.0 || p.x == 0.5) && p.y == 64.0 && (p.z == 0.0 || p.z == 0.5))
                    || (m.id == "map1" && p.x == 0.5 && p.y == 201.0 && p.z == 0.5)
                    || (m.id == "map6" && (p.x - 62.7).abs() < 0.05 && (p.y - 62.0).abs() < 0.05 && (p.z - 5.6).abs() < 0.05)
                    || (m.id == "map8" && (p.x == 114.0 || p.x == 114.5) && p.y == 122.0 && (p.z == 135.0 || p.z == 135.5))
                    || (m.id == "map8" && (p.x - (-139.7)).abs() < 0.05 && (p.y - 73.0).abs() < 0.05 && (p.z - 51.6).abs() < 0.05)
                    || (m.id == "map9" && (p.x == -12.0 || p.x == -11.5) && p.y == 63.0 && (p.z == -14.0 || p.z == -13.5));
                if is_legacy_default
                    && let Some(def_m) = defaults.iter().find(|d| d.id == m.id)
                    && m.mine_position != def_m.mine_position
                {
                    m.mine_position = def_m.mine_position;
                    dirty = true;
                }
            }
            for acc in &mut store.accounts {
                if !acc.auto_pv_deposit {
                    acc.auto_pv_deposit = true;
                    dirty = true;
                }
            }
            if dirty {
                let _ = store.save();
            }
            return store;
        }
        let default = Self {
            path,
            ..Self::default()
        };
        let _ = default.save();
        default
    }

    pub fn save(&self) -> Result<(), String> {
        let path = if self.path.as_os_str().is_empty() {
            Self::store_path()
        } else {
            self.path.clone()
        };
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = std::fs::create_dir_all(parent);
        }
        let json = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(&path, json).map_err(|e| e.to_string())
    }
}

// ============================================================================
// DTOs FOR WEB DASHBOARD & SSE
// ============================================================================

#[derive(Clone, Debug, Deserialize)]
pub struct BossFarmStartReq {
    #[serde(default)]
    pub ids: Vec<String>,
    #[serde(default)]
    pub map_id: String, // "map6" | "map7" | "map8" | "map9" | "map10"
    #[serde(default)]
    pub map_ids: Vec<String>, // multi-boss rotation list in user-selected order
}

#[derive(Clone, Debug, Deserialize)]
pub struct BossFarmStopReq {
    #[serde(default)]
    pub ids: Vec<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct DungeonScanReq {
    pub account_id: String,
    #[serde(default = "default_dungeon_map_id")]
    pub map_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DungeonClickStep {
    pub slot: usize,
    #[serde(default)]
    pub right_click: bool,
    #[serde(default)]
    pub name: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct DungeonClickReq {
    pub account_id: String,
    #[serde(default = "default_dungeon_map_id")]
    pub map_id: String,
    pub slot: usize,
    #[serde(default)]
    pub right_click: bool,
}

#[derive(Clone, Debug, Deserialize)]
pub struct DungeonCloseReq {
    pub account_id: String,
}

fn default_dungeon_map_id() -> String {
    "noel".to_string()
}

#[derive(Clone, Debug, Serialize)]
pub struct DungeonGuiDto {
    pub account_id: String,
    pub username: String,
    pub map_id: String,
    pub title: String,
    pub rows: usize,
    pub slots: Vec<Option<InventoryItemDto>>,
    pub teleported: bool,
    pub menu_closed: bool,
    pub screen_changed: bool,
}

#[derive(Clone, Debug, Deserialize)]
pub struct DungeonStartReq {
    #[serde(default)]
    pub ids: Vec<String>,
    #[serde(default = "default_dungeon_map_id")]
    pub map_id: String,
    #[serde(default)]
    pub difficulty_slot: Option<usize>,
    #[serde(default)]
    pub difficulty_name: String,
    #[serde(default)]
    pub difficulty_clicks: Vec<DungeonClickStep>,
    #[serde(default)]
    pub live_prepared_account_id: Option<String>,
    #[serde(default)]
    pub confirm_slot: Option<usize>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct DungeonStopReq {
    #[serde(default)]
    pub ids: Vec<String>,
}

#[derive(Clone, Copy, Debug)]
struct ReversePortalMineRoute {
    warp_map_id: &'static str,
    warp_map_label: &'static str,
    default_warp_slot: usize,
    portal_coord: Coord,
    pre_drop_waypoint: Option<Coord>,
}

/// Special reverse-portal mine routes (active only when `route_mode != "normal"`):
/// - Map 6 ("far"): warp to Map 7 -> walk into reverse portal (-3, 65, 0.5) -> back to Map 6 -> walk to map6 mine_position
/// - Map 8 ("far"): warp to Map 9 -> walk into reverse portal (0.5, 63, 8) -> back to Map 8 -> walk to pre-drop (49.63, 163, 203.16) -> drop to map8 mine_position
/// - Map 6 / Map 8 ("normal"): returns `None` -> warps directly to Map 6 / Map 8 and walks straight to mine_position!
fn reverse_portal_mine_route(map_cfg: &MapConfig) -> Option<ReversePortalMineRoute> {
    if map_cfg.mode != "mine" {
        return None;
    }
    if map_cfg.route_mode.trim().eq_ignore_ascii_case("normal") {
        return None;
    }
    match map_cfg.id.trim().to_ascii_lowercase().as_str() {
        "map6" => Some(ReversePortalMineRoute {
            warp_map_id: "map7",
            warp_map_label: "Map 7",
            default_warp_slot: 16,
            portal_coord: Coord::new(-3.0, 65.0, 0.5),
            pre_drop_waypoint: None,
        }),
        "map8" => Some(ReversePortalMineRoute {
            warp_map_id: "map9",
            warp_map_label: "Map 9",
            default_warp_slot: 20,
            portal_coord: Coord::new(0.5, 63.0, 8.0),
            pre_drop_waypoint: Some(Coord::new(49.63, 163.0, 203.16)),
        }),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug)]
struct BossFarmRoute {
    boss_map_id: &'static str,
    boss_map_label: &'static str,
    warp_map_id: &'static str,
    default_warp_slot: usize,
    portal_coord: Coord,
    required_helmet: Option<&'static str>,
    pre_climb_coord: Option<Coord>,
    climb_target_coord: Option<Coord>,
    boss_anchor: Coord,
    underwater: bool,
}

fn boss_farm_route_for_map(map_id: &str) -> Option<BossFarmRoute> {
    match map_id.trim().to_lowercase().as_str() {
        "map6" | "6" => Some(BossFarmRoute {
            boss_map_id: "map6",
            boss_map_label: "Boss Map 6 – Ocean",
            warp_map_id: "map7",
            default_warp_slot: 16,
            portal_coord: Coord::new(-3.0, 65.0, 0.5),
            required_helmet: Some("Scuba Helmet"),
            pre_climb_coord: None,
            climb_target_coord: None,
            boss_anchor: Coord::new(253.48, 96.0, 2.45),
            underwater: true,
        }),
        "map7" | "7" => Some(BossFarmRoute {
            boss_map_id: "map7",
            boss_map_label: "Boss Map 7 – Acid",
            warp_map_id: "map8",
            default_warp_slot: 19,
            portal_coord: Coord::new(0.4, 64.0, -6.0),
            required_helmet: Some("Hazmat Helmet"),
            pre_climb_coord: Some(Coord::new(233.43, 122.0, -112.5)),
            climb_target_coord: Some(Coord::new(238.0, 126.0, -112.5)),
            boss_anchor: Coord::new(158.43, 130.0, 91.52),
            underwater: false,
        }),
        "map8" | "8" => Some(BossFarmRoute {
            boss_map_id: "map8",
            boss_map_label: "Boss Map 8 – Steampunk",
            warp_map_id: "map9",
            default_warp_slot: 20,
            portal_coord: Coord::new(0.5, 63.0, 8.0),
            required_helmet: None,
            pre_climb_coord: None,
            climb_target_coord: None,
            boss_anchor: Coord::new(-135.49, 186.0, 262.42),
            underwater: false,
        }),
        "map9" | "9" => Some(BossFarmRoute {
            boss_map_id: "map9",
            boss_map_label: "Boss Map 9 – Sakura Forest",
            warp_map_id: "map10",
            default_warp_slot: 21,
            portal_coord: Coord::new(6.0, 64.0, 1.0),
            required_helmet: None,
            pre_climb_coord: None,
            climb_target_coord: None,
            boss_anchor: Coord::new(-111.56, 124.0, -74.3),
            underwater: false,
        }),
        "map10" | "10" => Some(BossFarmRoute {
            boss_map_id: "map10",
            boss_map_label: "Boss Map 10 – Wild West",
            warp_map_id: "map11",
            default_warp_slot: 22,
            portal_coord: Coord::new(1955.0, 14.0, 693.0),
            required_helmet: None,
            pre_climb_coord: None,
            climb_target_coord: None,
            boss_anchor: Coord::new(-224.55, 199.0, -177.3),
            underwater: false,
        }),
        _ => None,
    }
}

fn resolve_boss_farm_routes(map_ids: &[String], fallback_map_id: &str) -> Vec<BossFarmRoute> {
    let mut routes: Vec<BossFarmRoute> = Vec::new();
    for raw in map_ids {
        if let Some(route) = boss_farm_route_for_map(raw)
            && !routes.iter().any(|r| r.boss_map_id == route.boss_map_id)
        {
            routes.push(route);
        }
    }
    if routes.is_empty()
        && !fallback_map_id.trim().is_empty()
        && let Some(route) = boss_farm_route_for_map(fallback_map_id)
    {
        routes.push(route);
    }
    routes
}

fn resolve_saved_boss_farm_state(
    active_map: Option<&str>,
    queue: &[String],
) -> Option<(Vec<BossFarmRoute>, usize)> {
    let fallback = active_map.unwrap_or("");
    let routes = resolve_boss_farm_routes(queue, fallback);
    if routes.is_empty() {
        return None;
    }
    let start_idx = active_map
        .and_then(|cur| {
            let norm = cur.trim().to_lowercase();
            routes.iter().position(|r| r.boss_map_id == norm)
        })
        .unwrap_or(0);
    Some((routes, start_idx))
}

#[derive(Clone, Debug, Serialize)]
pub struct Vec3Dto {
    pub x: f64,
    pub y: f64,
    pub z: f64,
}

#[derive(Clone, Debug, Serialize)]
pub struct LogEntry {
    pub id: u64,
    pub time: String,
    pub kind: String, // "system" | "chat" | "success" | "warn" | "error"
    pub account_id: Option<String>,
    pub username: Option<String>,
    pub message: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct AccountStatusDto {
    pub id: String,
    pub username: String,
    pub map_id: String,
    pub map_name: String,
    pub map_mode: String,
    pub pinned: bool,
    pub notes: String,
    pub proxy: String,
    pub auto_reconnect: bool,
    pub phase: String, // stopped | stopping | connecting | online | warping | navigating | farming | reconnecting
    pub running: bool,
    pub connected: bool,
    pub login_started: bool,
    pub warp_selected: bool,
    pub waiting_for_warp_menu: bool,
    pub autoclick_active: bool,
    pub anti_afk_running: bool,
    pub vao_dao_in_progress: bool,
    pub farm_mode: bool,
    pub killaura_active: bool,
    pub farm_weapon: Option<String>,
    pub boss_farm_map: Option<String>,
    pub boss_farm_maps: Vec<String>,
    pub dungeon_map: Option<String>,
    pub dungeon_stage: Option<u8>,
    pub dungeon_stage_text: Option<String>,
    pub nuker_mode: bool,
    pub nuker_active: bool,
    pub mine_tool: Option<String>,
    pub nuker_mined_count: u64,
    pub auto_prestige: bool,
    pub auto_pv_deposit: bool,
    pub prestige_req_level: Option<u32>,
    pub prestige_req_money: Option<String>,
    pub position: Option<Vec3Dto>,
    pub distance_to_mine: Option<f64>,
    pub health: Option<f32>,
    pub food: Option<u32>,
    pub xp_level: Option<u32>,
    pub xp_progress: Option<f32>,
    pub xp_total: Option<u32>,
    pub ping_ms: Option<i32>,
    pub money: Option<String>,
    pub prestige: Option<String>,
    pub ascension: Option<String>,
    pub stats_scanned_at: Option<String>,
    pub mastery_scanned_at: Option<String>,
    pub afk_points: u32,
    pub afk_elapsed_secs: Option<u64>,
    pub afk_next_point_secs: Option<u64>,
    pub last_error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct SummaryCounts {
    pub total: usize,
    pub running: usize,
    pub online: usize,
    pub farming: usize,
    pub afk: usize,
    pub reconnecting: usize,
    pub stopped: usize,
    pub pinned: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct StateSnapshot {
    pub settings: GlobalSettings,
    pub maps: Vec<MapConfig>,
    pub accounts: Vec<AccountConfig>,
    pub statuses: Vec<AccountStatusDto>,
    pub counts: SummaryCounts,
    pub tasks: TasksSnapshotDto,
}

#[derive(Clone, Debug, Serialize)]
pub struct InitialDashboardDto {
    pub state: StateSnapshot,
    pub logs: Vec<LogEntry>,
}

#[derive(Clone, Debug, Serialize)]
pub struct InventoryItemDto {
    pub slot: usize,
    pub item_id: String,
    pub count: i32,
    pub custom_name: Option<String>,
    pub lore: Vec<String>,
    pub damage: Option<i32>,
    pub max_damage: Option<i32>,
}

#[derive(Clone, Debug, Serialize)]
pub struct AccountInventoryDto {
    pub account_id: String,
    pub username: String,
    pub selected_hotbar_slot: u8,
    pub armor: Vec<Option<InventoryItemDto>>,
    pub offhand: Option<InventoryItemDto>,
    pub main: Vec<Option<InventoryItemDto>>,
    pub hotbar: Vec<Option<InventoryItemDto>>,
    pub container_title: Option<String>,
    pub container_slots: Vec<Option<InventoryItemDto>>,
}

#[derive(Clone, Debug, Serialize)]
pub struct StatsGuiSnapshotDto {
    pub account_id: String,
    pub username: String,
    pub title: String,
    pub scanned_at: String,
    pub slots: Vec<Option<InventoryItemDto>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CollectItemFilter {
    pub item_id: String,
    #[serde(default)]
    pub custom_name: Option<String>,
    #[serde(default)]
    pub match_any_name: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CollectSlotTarget {
    #[serde(default)]
    pub account_id: String, // empty = apply to any target account, or specific account id
    pub source: String,     // "inventory" | "pv1" | "pv2" | "pv3" | "pv4"
    pub slot: usize,        // 9..=35 for inventory, 0..N for pv container
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DropSlotReq {
    pub id: String,
    pub source: String, // "inventory" | "pv1" | "pv2" | "pv3" | "pv4" | "current_container"
    pub slot: usize,
    #[serde(default)]
    pub single: bool, // true = drop 1 item (Q), false = drop full stack in that 1 slot (Ctrl+Q)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CollectRequest {
    #[serde(default)]
    pub account_ids: Vec<String>,
    #[serde(default = "default_true")]
    pub drop_inventory: bool,
    #[serde(default)]
    pub pvs: Vec<u8>,
    #[serde(default = "default_collect_filter_mode")]
    pub filter_mode: String, // "all" | "selected"
    #[serde(default)]
    pub selected_items: Vec<CollectItemFilter>,
    #[serde(default)]
    pub selected_slots: Vec<CollectSlotTarget>,
    #[serde(default = "default_collect_drop_limit")]
    pub drop_limit: String, // "all" | "one_stack" | "one_item"
    #[serde(default = "default_collect_position")]
    pub position: Coord,
    #[serde(default = "default_collect_yaw")]
    pub yaw: f32,
    #[serde(default = "default_collect_pitch")]
    pub pitch: f32,
    #[serde(default = "default_collect_stagger_ms")]
    pub stagger_ms: u64,
}

fn default_collect_filter_mode() -> String {
    "all".to_string()
}

fn default_collect_drop_limit() -> String {
    "all".to_string()
}

fn default_collect_position() -> Coord {
    Coord::new(5037.56, 50.0, 4969.34)
}

fn default_collect_yaw() -> f32 {
    178.9
}

fn default_collect_pitch() -> f32 {
    8.1
}

fn default_collect_stagger_ms() -> u64 {
    1200
}

#[derive(Clone, Debug, Deserialize)]
pub struct ScanCollectReq {
    #[serde(default)]
    pub account_ids: Vec<String>,
    #[serde(default)]
    pub scan_pvs: Vec<u8>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ScannedItemDto {
    pub item_id: String,
    pub custom_name: Option<String>,
    pub total_count: i64,
    pub stacks: usize,
    pub sources: Vec<String>,
}

fn strip_mc_colors(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '§' {
            let _ = chars.next();
        } else {
            out.push(c);
        }
    }
    out.trim().to_string()
}

fn kind_path(kind: impl std::fmt::Display) -> String {
    let s = kind.to_string();
    s.strip_prefix("minecraft:").unwrap_or(&s).to_string()
}

fn is_tool_or_equipment(stack: &ItemStack) -> bool {
    if stack.is_empty() {
        return true;
    }
    if stack.get_component::<Tool>().is_some() || stack.get_component::<Weapon>().is_some() {
        return true;
    }
    let id_str = kind_path(stack.kind());
    let id = id_str.as_str();
    const SUFFIXES: &[&str] = &[
        "_pickaxe",
        "_axe",
        "_shovel",
        "_hoe",
        "_sword",
        "_helmet",
        "_chestplate",
        "_leggings",
        "_boots",
        "_horse_armor",
        "_on_a_stick",
        "_spear",
    ];
    if SUFFIXES.iter().any(|s| id.ends_with(s)) {
        return true;
    }
    matches!(
        id,
        "bow"
            | "crossbow"
            | "trident"
            | "shield"
            | "fishing_rod"
            | "shears"
            | "flint_and_steel"
            | "elytra"
            | "mace"
            | "spyglass"
            | "brush"
            | "compass"
            | "recovery_compass"
            | "clock"
            | "totem_of_undying"
            | "goat_horn"
            | "lead"
            | "bundle"
            | "writable_book"
            | "written_book"
            | "turtle_helmet"
    )
}

fn stack_item_identity(stack: &ItemStack) -> Option<(String, Option<String>)> {
    if stack.is_empty() {
        return None;
    }
    let item_id = kind_path(stack.kind());
    let custom_name = stack
        .get_component::<CustomName>()
        .map(|c| strip_mc_colors(&c.name.to_string()))
        .or_else(|| {
            stack
                .get_component::<ItemName>()
                .map(|c| strip_mc_colors(&c.name.to_string()))
        })
        .filter(|s| !s.is_empty());
    Some((item_id, custom_name))
}

fn matches_collect_filter(stack: &ItemStack, req: &CollectRequest) -> Option<String> {
    if stack.is_empty() || is_tool_or_equipment(stack) {
        return None;
    }
    let (item_id, custom_name) = stack_item_identity(stack)?;
    let exact_key = format!(
        "{}::{}",
        item_id.to_lowercase(),
        custom_name
            .as_deref()
            .unwrap_or("")
            .to_lowercase()
    );

    if req.filter_mode != "selected" {
        return Some(exact_key);
    }

    for f in &req.selected_items {
        let want_id = f
            .item_id
            .trim()
            .trim_start_matches("minecraft:")
            .to_lowercase();
        if want_id.is_empty() || want_id != item_id.to_lowercase() {
            continue;
        }
        if f.match_any_name {
            return Some(format!("{want_id}::*"));
        }
        let want_name = f
            .custom_name
            .as_deref()
            .map(strip_mc_colors)
            .unwrap_or_default()
            .to_lowercase();
        let have_name = custom_name.as_deref().unwrap_or("").to_lowercase();
        if want_name == have_name {
            return Some(exact_key);
        }
    }
    None
}

fn item_stack_to_dto(slot: usize, stack: &ItemStack) -> Option<InventoryItemDto> {
    if stack.is_empty() {
        return None;
    }
    let item_id = kind_path(stack.kind());
    let custom_name = stack
        .get_component::<CustomName>()
        .map(|c| c.name.to_string())
        .or_else(|| stack.get_component::<ItemName>().map(|c| c.name.to_string()));
    let lore = stack
        .get_component::<Lore>()
        .map(|l| l.lines.iter().map(|line| line.to_string()).collect())
        .unwrap_or_default();
    let damage = stack.get_component::<Damage>().map(|d| d.amount);
    let max_damage = stack.get_component::<MaxDamage>().map(|d| d.amount);
    Some(InventoryItemDto {
        slot,
        item_id,
        count: stack.count(),
        custom_name,
        lore,
        damage,
        max_damage,
    })
}

#[derive(Clone, Debug)]
pub enum BroadcastMsg {
    Log(LogEntry),
    State(StateSnapshot),
}

// ============================================================================
// PER-ACCOUNT RUNTIME
// ============================================================================

struct AccountRuntimeInner {
    phase: String,
    running: bool,
    login_started: bool,
    warp_selected: bool,
    waiting_for_warp_menu: bool,
    autoclick_sent: bool,
    watching_autoclick_chat: bool,
    autoclick_confirmed_on: bool,
    autoclick_turned_off: bool,
    autoclick_need_block: bool,
    thoi_gian_autoclick_cuoi: Instant,
    dang_thuc_thi_vao_dao: bool,
    last_error: Option<String>,
    session_id: u64,
    run_id: u64,
    client: Option<Client>,
    bot_thread: Option<std::thread::JoinHandle<()>>,
    stop_tx: Option<tokio::sync::oneshot::Sender<()>>,
    anti_afk_task: Option<JoinHandle<()>>,
    watchdog_task: Option<JoinHandle<()>>,
    killaura_task: Option<JoinHandle<()>>,
    mine_tool_task: Option<JoinHandle<()>>,
    nuker_task: Option<JoinHandle<()>>,
    prestige_task: Option<JoinHandle<()>>,
    hoisuc_task: Option<JoinHandle<()>>,
    auto_pv_task: Option<JoinHandle<()>>,
    afk_task: Option<JoinHandle<()>>,
    afk_entered_at: Option<Instant>,
    afk_points: u32,
    farm_weapon: Option<String>,
    boss_farm_map: Option<String>,
    boss_farm_queue: Vec<String>,
    dungeon_map: Option<String>,
    dungeon_stage: Option<u8>,
    dungeon_stage_text: Option<String>,
    dungeon_enemies_left: Option<u32>,
    dungeon_completed: bool,
    #[allow(dead_code)]
    dungeon_stage_updated_at: Option<Instant>,
    dungeon_bossbar_seen_at: Option<Instant>,
    mine_tool_name: Option<String>,
    nuker_mined_count: u64,
    money: Option<String>,
    prestige: Option<String>,
    ascension: Option<String>,
    live_xp_level: Option<u32>,
    live_xp_progress: Option<f32>,
    live_xp_total: Option<u32>,
    last_xp_emit: Instant,
    scoreboard_level: Option<u32>,
    scoreboard_teams: HashMap<String, (String, String)>,
    prestige_req_level: Option<u32>,
    prestige_req_money: Option<String>,
    stats_gui: Option<StatsGuiSnapshotDto>,
    mastery_gui: Option<StatsGuiSnapshotDto>,
    last_guild_reroll_at: Option<Instant>,
    last_login_sent_at: Option<Instant>,
    last_hub_recovery_at: Option<Instant>,
    last_death_recovery_at: Option<Instant>,
    active_task_handle: Option<JoinHandle<()>>,
    active_table_item_slot: Option<(usize, usize)>,
    flow_task: Option<JoinHandle<()>>,
    last_power_fps: u32,
    last_power_tps: u32,
    last_view_dist: u8,
    last_score_emit: Instant,
    #[allow(dead_code)]
    last_mine_reset_at: Option<Instant>,
    last_tool_retry_at: Option<Instant>,
    tool_override_until: Option<Instant>,
    last_drift_walk_at: Option<Instant>,
    last_chat_event_reply: Option<(String, Instant)>,
    startup_daily_scheduled: bool,
    manual_idle: bool,
}

impl Default for AccountRuntimeInner {
    fn default() -> Self {
        Self {
            phase: "stopped".to_string(),
            running: false,
            login_started: false,
            warp_selected: false,
            waiting_for_warp_menu: false,
            autoclick_sent: false,
            watching_autoclick_chat: false,
            autoclick_confirmed_on: false,
            autoclick_turned_off: false,
            autoclick_need_block: false,
            thoi_gian_autoclick_cuoi: Instant::now(),
            dang_thuc_thi_vao_dao: false,
            last_error: None,
            session_id: 0,
            run_id: 0,
            client: None,
            bot_thread: None,
            stop_tx: None,
            anti_afk_task: None,
            watchdog_task: None,
            killaura_task: None,
            mine_tool_task: None,
            nuker_task: None,
            prestige_task: None,
            hoisuc_task: None,
            auto_pv_task: None,
            afk_task: None,
            afk_entered_at: None,
            afk_points: 0,
            farm_weapon: None,
            boss_farm_map: None,
            boss_farm_queue: Vec::new(),
            dungeon_map: None,
            dungeon_stage: None,
            dungeon_stage_text: None,
            dungeon_enemies_left: None,
            dungeon_completed: false,
            dungeon_stage_updated_at: None,
            dungeon_bossbar_seen_at: None,
            mine_tool_name: None,
            nuker_mined_count: 0,
            money: None,
            prestige: None,
            ascension: None,
            live_xp_level: None,
            live_xp_progress: None,
            live_xp_total: None,
            last_xp_emit: Instant::now() - Duration::from_secs(10),
            scoreboard_level: None,
            scoreboard_teams: HashMap::new(),
            prestige_req_level: None,
            prestige_req_money: None,
            stats_gui: None,
            mastery_gui: None,
            last_guild_reroll_at: None,
            last_login_sent_at: None,
            last_hub_recovery_at: None,
            last_death_recovery_at: None,
            active_task_handle: None,
            active_table_item_slot: None,
            flow_task: None,
            last_power_fps: 0,
            last_power_tps: 0,
            last_view_dist: 0,
            last_score_emit: Instant::now() - Duration::from_secs(10),
            last_mine_reset_at: None,
            last_tool_retry_at: None,
            tool_override_until: None,
            last_drift_walk_at: None,
            last_chat_event_reply: None,
            startup_daily_scheduled: false,
            manual_idle: false,
        }
    }
}

pub struct AccountRunner {
    pub account_id: String,
    inner: Mutex<AccountRuntimeInner>,
    shutting_down: AtomicBool,
    task_cancelled: AtomicBool,
    slot22_seq: AtomicU64,
    nav_gen: AtomicU64,
    nav_cancel_notify: tokio::sync::Notify,
}

fn exit_client(client: &Client) {
    client
        .ecs
        .lock()
        .write_message(azalea::prelude::AppExit::Success);
}

/// Applies dynamic ECS FPS/TPS throttling and render distance reduction only when
/// changed, always releasing `runner.inner` before touching `bot.ecs`.
fn apply_bot_power_profile(
    bot: &Client,
    runner: &AccountRunner,
    fps: u32,
    tps: u32,
    view_dist: u8,
) {
    let view_dist = view_dist.clamp(2, 8);
    let (rates_changed, vd_changed) = {
        let mut rt = runner.inner.lock();
        let rc = rt.last_power_fps != fps || rt.last_power_tps != tps;
        let vc = rt.last_view_dist != view_dist;
        if rc {
            rt.last_power_fps = fps;
            rt.last_power_tps = tps;
        }
        if vc {
            rt.last_view_dist = view_dist;
        }
        (rc, vc)
    };
    if rates_changed {
        bot.set_low_power_rates(fps, tps);
    }
    if vd_changed {
        bot.set_client_information(ClientInformation {
            view_distance: view_dist,
            ..Default::default()
        });
    }
}

/// Maps the current bot operating phase to an automatic low-power profile:
/// - `afk` / `online` (standing still): 6 FPS / 6 TPS / view distance 2
/// - `farming` (/autoclick mine): 10 FPS / 10 TPS / view distance 2
/// - `mob_farming`: 20 FPS / 20 TPS / view distance 3 (dynamically drops to 10/10 when no mobs nearby)
/// - `nuker` / `warping` / tasks / open GUI: 25 FPS / 20 TPS / view distance 3
/// - `navigating`: 30 FPS / 20 TPS / view distance 6
fn sync_power_profile_for_phase_with_min_vd(
    bot: &Client,
    runner: &AccountRunner,
    phase: &str,
    container_open: bool,
    min_vd: u8,
) {
    let (fps, tps, vd) = if container_open {
        (25, 20, 3)
    } else {
        match phase {
            "navigating" => (30, 20, 8),
            "nuker" | "warping" | "collecting" | "guild_task" | "enchanting" | "reforging" => {
                (25, 20, 3)
            }
            "mob_farming" => (20, 20, 3),
            "boss_farming" => (20, 20, 4),
            "dungeon" => (25, 20, 4),
            "farming" => {
                if runner.inner.lock().autoclick_need_block {
                    (20, 20, 2)
                } else {
                    (10, 10, 2)
                }
            }
            "afk" | "online" | "standing" => (6, 6, 2),
            _ => (20, 20, 2),
        }
    };
    apply_bot_power_profile(bot, runner, fps, tps, vd.max(min_vd));
}

impl AccountRunner {
    fn new(account_id: String) -> Arc<Self> {
        Arc::new(Self {
            account_id,
            inner: Mutex::new(AccountRuntimeInner::default()),
            shutting_down: AtomicBool::new(false),
            task_cancelled: AtomicBool::new(false),
            slot22_seq: AtomicU64::new(0),
            nav_gen: AtomicU64::new(0),
            nav_cancel_notify: tokio::sync::Notify::new(),
        })
    }

    fn next_nav_gen(&self) -> u64 {
        self.nav_gen.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn cancel_nav(&self) {
        self.nav_gen.fetch_add(1, Ordering::SeqCst);
        self.nav_cancel_notify.notify_waiters();
    }

    fn is_nav_valid(&self, bot: &Client, session_id: u64, nav_gen: u64) -> bool {
        self.is_session_valid(bot, session_id) && self.nav_gen.load(Ordering::SeqCst) == nav_gen
    }

    fn is_task_cancelled(&self) -> bool {
        self.task_cancelled.load(Ordering::SeqCst)
    }

    fn halt_all_movement_and_loops(&self) {
        self.cancel_nav();
        let client_opt = {
            let mut rt = self.inner.lock();
            rt.dang_thuc_thi_vao_dao = false;
            rt.autoclick_sent = false;
            rt.waiting_for_warp_menu = false;
            rt.watching_autoclick_chat = false;
            rt.afk_entered_at = None;
            if let Some(h) = rt.killaura_task.take() {
                h.abort();
            }
            if let Some(h) = rt.nuker_task.take() {
                h.abort();
            }
            if let Some(h) = rt.mine_tool_task.take() {
                h.abort();
            }
            if let Some(h) = rt.afk_task.take() {
                h.abort();
            }
            rt.client.clone()
        };
        if let Some(c) = client_opt {
            safe_force_stop_pathfinding(&c);
        }
    }

    fn abort_flow_task(&self) {
        if let Some(h) = self.inner.lock().flow_task.take() {
            h.abort();
        }
    }

    fn spawn_flow_task<F>(&self, fut: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let mut rt = self.inner.lock();
        if let Some(old) = rt.flow_task.take() {
            old.abort();
        }
        rt.flow_task = Some(tokio::spawn(fut));
    }

    fn cancel_active_task(&self) {
        self.task_cancelled.store(true, Ordering::SeqCst);
        self.abort_flow_task();
        self.halt_all_movement_and_loops();
        let mut rt = self.inner.lock();
        if let Some(h) = rt.active_task_handle.take() {
            h.abort();
        }
        rt.boss_farm_map = None;
        rt.boss_farm_queue.clear();
        rt.dungeon_map = None;
        rt.dungeon_stage = None;
        rt.dungeon_stage_text = None;
        rt.dungeon_enemies_left = None;
        rt.dungeon_completed = false;
        if matches!(
            rt.phase.as_str(),
            "guild_task" | "enchanting" | "reforging" | "boss_farming" | "dungeon"
        ) {
            rt.phase = "online".to_string();
        }
    }

    fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }

    fn is_session_valid(&self, bot: &Client, session_id: u64) -> bool {
        !self.is_shutting_down()
            && bot.logged_in()
            && self.inner.lock().session_id == session_id
    }

    fn reset_connection_state(&self, new_phase: &str) {
        self.cancel_nav();
        let mut rt = self.inner.lock();
        if let Some(h) = rt.flow_task.take() {
            h.abort();
        }
        rt.phase = new_phase.to_string();
        rt.login_started = false;
        rt.warp_selected = false;
        rt.waiting_for_warp_menu = false;
        rt.autoclick_sent = false;
        rt.watching_autoclick_chat = false;
        rt.dang_thuc_thi_vao_dao = false;
        rt.startup_daily_scheduled = false;
        rt.manual_idle = false;
        rt.boss_farm_map = None;
        rt.boss_farm_queue.clear();
        rt.dungeon_map = None;
        rt.dungeon_stage = None;
        rt.dungeon_stage_text = None;
        rt.dungeon_enemies_left = None;
        rt.dungeon_completed = false;
        rt.dungeon_bossbar_seen_at = None;
        rt.thoi_gian_autoclick_cuoi = Instant::now();
        rt.session_id = rt.session_id.wrapping_add(1);
        if let Some(h) = rt.anti_afk_task.take() {
            h.abort();
        }
        if let Some(h) = rt.killaura_task.take() {
            h.abort();
        }
        if let Some(h) = rt.mine_tool_task.take() {
            h.abort();
        }
        if let Some(h) = rt.nuker_task.take() {
            h.abort();
        }
        if let Some(h) = rt.prestige_task.take() {
            h.abort();
        }
        if let Some(h) = rt.hoisuc_task.take() {
            h.abort();
        }
        if let Some(h) = rt.auto_pv_task.take() {
            h.abort();
        }
        if let Some(h) = rt.afk_task.take() {
            h.abort();
        }
        rt.afk_entered_at = None;
        if let Some(h) = rt.active_task_handle.take() {
            h.abort();
        }
        rt.active_table_item_slot = None;
        rt.farm_weapon = None;
        rt.mine_tool_name = None;
        rt.nuker_mined_count = 0;
        rt.scoreboard_teams.clear();
        rt.live_xp_level = None;
        rt.live_xp_progress = None;
        rt.live_xp_total = None;
        rt.scoreboard_level = None;
        rt.last_power_fps = 0;
        rt.last_power_tps = 0;
        rt.last_view_dist = 0;
        rt.last_mine_reset_at = None;
        rt.last_death_recovery_at = None;
    }

    fn set_phase(&self, phase: &str) {
        self.inner.lock().phase = phase.to_string();
    }
}

// ============================================================================
// MULTI-ACCOUNT MANAGER
// ============================================================================

pub struct BotManager {
    store: Mutex<ManagerStore>,
    runners: Mutex<HashMap<String, Arc<AccountRunner>>>,
    logs: Mutex<VecDeque<LogEntry>>,
    log_counter: AtomicU64,
    id_counter: AtomicU64,
    events_tx: broadcast::Sender<BroadcastMsg>,
    guild_scans: Mutex<HashMap<String, GuildScanDto>>,
    guild_active: Mutex<HashMap<String, GuildActiveStatusDto>>,
    enchant_table_scans: Mutex<HashMap<String, Vec<Option<InventoryItemDto>>>>,
    enchant_active: Mutex<HashMap<String, EnchantActiveStatusDto>>,
    reforge_table_scans: Mutex<HashMap<String, Vec<Option<InventoryItemDto>>>>,
    reforge_active: Mutex<HashMap<String, EnchantActiveStatusDto>>,
    auto_daily_enabled: AtomicBool,
    hidden_chat_event_enabled: AtomicBool,
    last_global_chat_event: Mutex<Option<(String, Instant)>>,
}

impl BotManager {
    pub fn new_in_memory() -> Arc<Self> {
        let (events_tx, _) = broadcast::channel(64);
        Arc::new(Self {
            store: Mutex::new(ManagerStore::default()),
            runners: Mutex::new(HashMap::new()),
            logs: Mutex::new(VecDeque::with_capacity(64)),
            log_counter: AtomicU64::new(1),
            id_counter: AtomicU64::new(1),
            events_tx,
            guild_scans: Mutex::new(HashMap::new()),
            guild_active: Mutex::new(HashMap::new()),
            enchant_table_scans: Mutex::new(HashMap::new()),
            enchant_active: Mutex::new(HashMap::new()),
            reforge_table_scans: Mutex::new(HashMap::new()),
            reforge_active: Mutex::new(HashMap::new()),
            auto_daily_enabled: AtomicBool::new(true),
            hidden_chat_event_enabled: AtomicBool::new(false),
            last_global_chat_event: Mutex::new(None),
        })
    }

    pub fn new_with_path(path: PathBuf) -> Arc<Self> {
        let (events_tx, _) = broadcast::channel(1024);
        let store = ManagerStore::load_or_default_at(path);
        let mut runners = HashMap::new();
        for acc in &store.accounts {
            runners.insert(acc.id.clone(), AccountRunner::new(acc.id.clone()));
        }

        Arc::new(Self {
            store: Mutex::new(store),
            runners: Mutex::new(runners),
            logs: Mutex::new(VecDeque::with_capacity(MAX_LOGS)),
            log_counter: AtomicU64::new(1),
            id_counter: AtomicU64::new(1),
            events_tx,
            guild_scans: Mutex::new(HashMap::new()),
            guild_active: Mutex::new(HashMap::new()),
            enchant_table_scans: Mutex::new(HashMap::new()),
            enchant_active: Mutex::new(HashMap::new()),
            reforge_table_scans: Mutex::new(HashMap::new()),
            reforge_active: Mutex::new(HashMap::new()),
            auto_daily_enabled: AtomicBool::new(true),
            hidden_chat_event_enabled: AtomicBool::new(false),
            last_global_chat_event: Mutex::new(None),
        })
    }

    pub fn set_auto_daily_enabled(&self, enabled: bool) {
        self.auto_daily_enabled.store(enabled, Ordering::Relaxed);
    }

    pub fn is_auto_daily_enabled(&self) -> bool {
        self.auto_daily_enabled.load(Ordering::Relaxed)
    }

    pub fn set_hidden_chat_event_enabled(&self, enabled: bool) {
        self.hidden_chat_event_enabled
            .store(enabled, Ordering::Relaxed);
    }

    pub fn is_hidden_chat_event_enabled(&self) -> bool {
        self.hidden_chat_event_enabled.load(Ordering::Relaxed)
    }

    pub fn try_claim_chat_event(&self, account_id: &str, phrase: &str) -> bool {
        if !self.is_hidden_chat_event_enabled() {
            return false;
        }
        let selected = self
            .store
            .lock()
            .settings
            .chat_event_account_id
            .trim()
            .to_string();
        if selected.is_empty() {
            return false;
        }
        if selected != "__auto__" && selected != account_id {
            return false;
        }
        let mut guard = self.last_global_chat_event.lock();
        if let Some((ref prev, at)) = *guard
            && prev == phrase
            && at.elapsed() < Duration::from_secs(15)
        {
            return false;
        }
        *guard = Some((phrase.to_string(), Instant::now()));
        true
    }

    pub fn quick_counts(&self) -> (usize, usize) {
        let total = self.store.lock().accounts.len();
        let runners: Vec<Arc<AccountRunner>> = self.runners.lock().values().cloned().collect();
        let running = runners.iter().filter(|r| r.inner.lock().running).count();
        (total, running)
    }

    fn next_id(&self, prefix: &str) -> String {
        let n = self.id_counter.fetch_add(1, Ordering::Relaxed);
        let ts = Local::now().timestamp_millis();
        format!("{prefix}_{ts}_{n}")
    }

    pub fn subscribe(&self) -> broadcast::Receiver<BroadcastMsg> {
        self.events_tx.subscribe()
    }

    pub fn log_global(&self, kind: &str, msg: impl Into<String>) {
        self.push_log(kind, None, None, msg.into());
    }

    pub fn log_acc(&self, acc_id: &str, username: &str, kind: &str, msg: impl Into<String>) {
        self.push_log(
            kind,
            Some(acc_id.to_string()),
            Some(username.to_string()),
            msg.into(),
        );
    }

    fn push_log(
        &self,
        kind: &str,
        account_id: Option<String>,
        username: Option<String>,
        message: String,
    ) {
        let time = Local::now().format("%H:%M:%S").to_string();
        if let Some(ref u) = username {
            println!("[{time}] [{u}] {message}");
        } else {
            println!("[{time}] {message}");
        }

        let entry = LogEntry {
            id: self.log_counter.fetch_add(1, Ordering::Relaxed),
            time,
            kind: kind.to_string(),
            account_id,
            username,
            message,
        };

        {
            let mut logs = self.logs.lock();
            if logs.len() >= MAX_LOGS {
                logs.pop_front();
            }
            logs.push_back(entry.clone());
        }

        let _ = self.events_tx.send(BroadcastMsg::Log(entry));
    }

    pub fn clear_logs(&self) {
        self.logs.lock().clear();
    }

    pub fn emit_state(&self) {
        if self.events_tx.receiver_count() == 0 {
            return;
        }
        let snap = self.state_snapshot();
        let _ = self.events_tx.send(BroadcastMsg::State(snap));
    }

    fn get_or_create_runner(&self, acc_id: &str) -> Arc<AccountRunner> {
        let mut map = self.runners.lock();
        map.entry(acc_id.to_string())
            .or_insert_with(|| AccountRunner::new(acc_id.to_string()))
            .clone()
    }

    fn get_account(&self, acc_id: &str) -> Option<AccountConfig> {
        self.store
            .lock()
            .accounts
            .iter()
            .find(|a| a.id == acc_id)
            .cloned()
    }

    pub fn get_settings(&self) -> GlobalSettings {
        self.store.lock().settings.clone()
    }

    fn get_map_for_account(&self, acc: &AccountConfig) -> MapConfig {
        let store = self.store.lock();
        find_map(&store.maps, &acc.map_id)
            .or_else(|| store.maps.first())
            .cloned()
            .unwrap_or_else(|| {
                mk_default_map("map8", "Map 8 – Steampunk", "mine", 19, 114.62, 122.0, 145.7, true)
            })
    }

    pub fn state_snapshot(&self) -> StateSnapshot {
        let store = self.store.lock().clone();
        let runners_map = self.runners.lock().clone();

        let mut statuses = Vec::with_capacity(store.accounts.len());
        let mut counts = SummaryCounts {
            total: store.accounts.len(),
            running: 0,
            online: 0,
            farming: 0,
            afk: 0,
            reconnecting: 0,
            stopped: 0,
            pinned: 0,
        };

        for acc in &store.accounts {
            if acc.pinned {
                counts.pinned += 1;
            }
            let map_cfg = find_map(&store.maps, &acc.map_id).or_else(|| store.maps.first());
            let map_name = map_cfg
                .map(|m| m.name.clone())
                .unwrap_or_else(|| acc.map_id.clone());
            let map_mode = map_cfg
                .map(|m| m.mode.clone())
                .unwrap_or_else(|| "mine".to_string());

            let runner = runners_map.get(&acc.id);
            let (
                phase,
                running,
                login_started,
                warp_selected,
                waiting_for_warp_menu,
                autoclick_active,
                anti_afk_running,
                vao_dao_in_progress,
                killaura_active,
                farm_weapon,
                boss_farm_map,
                nuker_active,
                mine_tool,
                nuker_mined_count,
                money,
                prestige,
                ascension,
                live_xp_level,
                live_xp_progress,
                live_xp_total,
                scoreboard_level,
                prestige_req_level,
                prestige_req_money,
                stats_scanned_at,
                mastery_scanned_at,
                afk_points,
                afk_elapsed_secs,
                afk_next_point_secs,
                last_error,
                client_opt,
            ) = if let Some(r) = runner {
                let rt = r.inner.lock();
                let (afk_elapsed, afk_next) = if rt.phase == "afk"
                    && let Some(entered) = rt.afk_entered_at
                {
                    let el = entered.elapsed().as_secs();
                    let rem = 600u64.saturating_sub(el % 600);
                    (Some(el), Some(rem))
                } else {
                    (None, None)
                };
                (
                    rt.phase.clone(),
                    rt.running,
                    rt.login_started,
                    rt.warp_selected,
                    rt.waiting_for_warp_menu,
                    rt.autoclick_sent,
                    rt.anti_afk_task.is_some(),
                    rt.dang_thuc_thi_vao_dao,
                    rt.killaura_task.is_some(),
                    rt.farm_weapon.clone(),
                    rt.boss_farm_map.clone(),
                    rt.nuker_task.is_some(),
                    rt.mine_tool_name.clone(),
                    rt.nuker_mined_count,
                    rt.money.clone(),
                    rt.prestige.clone(),
                    rt.ascension.clone(),
                    rt.live_xp_level,
                    rt.live_xp_progress,
                    rt.live_xp_total,
                    rt.scoreboard_level,
                    rt.prestige_req_level,
                    rt.prestige_req_money.clone(),
                    rt.stats_gui.as_ref().map(|s| s.scanned_at.clone()),
                    rt.mastery_gui.as_ref().map(|s| s.scanned_at.clone()),
                    rt.afk_points,
                    afk_elapsed,
                    afk_next,
                    rt.last_error.clone(),
                    rt.client.clone(),
                )
            } else {
                (
                    "stopped".to_string(),
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    None,
                    None,
                    false,
                    None,
                    0,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    0,
                    None,
                    None,
                    None,
                    None,
                )
            };

            let mine_pos = map_cfg
                .map(|m| effective_target_coord_for_phase(acc, m, &phase))
                .unwrap_or_else(|| Coord::new(0.5, 64.0, 0.5));

            let mut connected = false;
            let mut position = None;
            let mut distance_to_mine = None;
            let mut health = None;
            let mut food = None;
            let mut xp_level = None;
            let mut xp_progress = None;
            let mut xp_total = None;
            let mut ping_ms = None;

            if let Some(client) = client_opt
                && client.logged_in()
            {
                connected = true;
                let pos = client.position();
                let dx = pos.x - mine_pos.x;
                let dz = pos.z - mine_pos.z;
                distance_to_mine = Some((dx * dx + dz * dz).sqrt());
                position = Some(Vec3Dto {
                    x: pos.x,
                    y: pos.y,
                    z: pos.z,
                });
                health = Some(client.health());
                food = Some(client.hunger().food);
                xp_level = live_xp_level.or(scoreboard_level);
                xp_progress = live_xp_progress;
                xp_total = live_xp_total;
                let tab = client.tab_list();
                if let Some(info) = tab.get(&client.uuid()) {
                    ping_ms = Some(info.latency);
                }
            }

            let (boss_farm_maps, dungeon_map, dungeon_stage, dungeon_stage_text) =
                if let Some(r) = runner {
                    let rt = r.inner.lock();
                    (
                        rt.boss_farm_queue.clone(),
                        rt.dungeon_map.clone(),
                        rt.dungeon_stage,
                        rt.dungeon_stage_text.clone(),
                    )
                } else {
                    (Vec::new(), None, None, None)
                };

            if running {
                counts.running += 1;
            } else {
                counts.stopped += 1;
            }
            if connected {
                counts.online += 1;
            }
            if phase == "farming"
                || phase == "mob_farming"
                || phase == "boss_farming"
                || phase == "dungeon"
                || phase == "nuker"
            {
                counts.farming += 1;
            }
            if phase == "afk" || (map_mode == "afk" && connected) {
                counts.afk += 1;
            }
            if phase == "reconnecting" {
                counts.reconnecting += 1;
            }

            statuses.push(AccountStatusDto {
                id: acc.id.clone(),
                username: acc.username.clone(),
                map_id: acc.map_id.clone(),
                map_name,
                map_mode,
                pinned: acc.pinned,
                notes: acc.notes.clone(),
                proxy: acc.proxy.clone(),
                auto_reconnect: acc.auto_reconnect,
                phase,
                running,
                connected,
                login_started,
                warp_selected,
                waiting_for_warp_menu,
                autoclick_active,
                anti_afk_running,
                vao_dao_in_progress,
                farm_mode: acc.farm_mode,
                killaura_active,
                farm_weapon,
                boss_farm_map,
                boss_farm_maps,
                dungeon_map,
                dungeon_stage,
                dungeon_stage_text,
                nuker_mode: acc.nuker_mode,
                nuker_active,
                mine_tool,
                nuker_mined_count,
                auto_prestige: acc.auto_prestige,
                auto_pv_deposit: true,
                prestige_req_level,
                prestige_req_money,
                position,
                distance_to_mine,
                health,
                food,
                xp_level,
                xp_progress,
                xp_total,
                ping_ms,
                money,
                prestige,
                ascension,
                stats_scanned_at,
                mastery_scanned_at,
                afk_points,
                afk_elapsed_secs,
                afk_next_point_secs,
                last_error,
            });
        }

        let mut guild_scans_vec: Vec<GuildScanDto> = self
            .guild_scans
            .lock()
            .values()
            .cloned()
            .collect();
        for gs in &mut guild_scans_vec {
            if let Some(r) = runners_map.get(&gs.account_id) {
                let rt = r.inner.lock();
                gs.reroll_cooldown_secs = rt
                    .last_guild_reroll_at
                    .map(|t| 900u64.saturating_sub(t.elapsed().as_secs()))
                    .unwrap_or(0);
            }
        }
        guild_scans_vec.sort_by(|a, b| a.username.cmp(&b.username));

        let tasks = TasksSnapshotDto {
            guild_scans: guild_scans_vec,
            guild_active: self.guild_active.lock().clone(),
            enchant_catalog: store.enchant_catalog.clone(),
            enchant_table_slots: self.enchant_table_scans.lock().clone(),
            enchant_active: self.enchant_active.lock().clone(),
            reforge_catalog: store.reforge_catalog.clone(),
            reforge_table_slots: self.reforge_table_scans.lock().clone(),
            reforge_active: self.reforge_active.lock().clone(),
        };

        StateSnapshot {
            settings: store.settings,
            maps: store.maps,
            accounts: store.accounts,
            statuses,
            counts,
            tasks,
        }
    }

    pub fn initial_dashboard(&self) -> InitialDashboardDto {
        InitialDashboardDto {
            state: self.state_snapshot(),
            logs: self.logs.lock().iter().cloned().collect(),
        }
    }

    // ------------------------------------------------------------------------
    // CRUD: ACCOUNTS, MAPS, SETTINGS
    // ------------------------------------------------------------------------

    pub fn upsert_account(
        &self,
        mut acc: AccountConfig,
        max_accounts: Option<usize>,
    ) -> Result<AccountConfig, String> {
        acc.username = acc.username.trim().to_string();
        if acc.username.is_empty() {
            return Err("Tên tài khoản không được để trống.".to_string());
        }
        acc.host = acc.host.trim().to_string();
        acc.proxy = acc.proxy.trim().to_string();
        acc.notes = acc.notes.trim().to_string();

        let is_new;
        {
            let mut store = self.store.lock();
            if let Some(found) = find_map(&store.maps, &acc.map_id) {
                acc.map_id = found.uid.clone();
            } else {
                acc.map_id = store
                    .maps
                    .iter()
                    .find(|m| m.released)
                    .or_else(|| store.maps.first())
                    .map(|m| m.uid.clone())
                    .unwrap_or_else(|| "map8".to_string());
            }

            let exists_idx = if acc.id.trim().is_empty() {
                None
            } else {
                store.accounts.iter().position(|a| a.id == acc.id)
            };

            if let Some(idx) = exists_idx {
                is_new = false;
                store.accounts[idx] = acc.clone();
            } else {
                if let Some(limit) = max_accounts
                    && store.accounts.len() >= limit
                {
                    let msg = if limit <= 5 {
                        format!(
                            "Key Mini chỉ cho phép thêm tối đa {limit} tài khoản! Nâng cấp lên Key Pro (15 acc) hoặc Key Premium (20 acc) để tăng giới hạn."
                        )
                    } else if limit <= 15 {
                        format!(
                            "Key Pro chỉ cho phép thêm tối đa {limit} tài khoản! Nâng cấp lên Key Premium để tăng giới hạn lên 20 tài khoản."
                        )
                    } else {
                        format!(
                            "Đã đạt giới hạn tối đa {limit} tài khoản của gói Key Premium."
                        )
                    };
                    return Err(msg);
                }
                if acc.id.trim().is_empty() {
                    acc.id = self.next_id("acc");
                }
                is_new = true;
                store.accounts.push(acc.clone());
            }
            store.save()?;
        }

        self.get_or_create_runner(&acc.id);
        self.log_global(
            "success",
            if is_new {
                format!("Đã thêm tài khoản mới: {}", acc.username)
            } else {
                format!("Đã cập nhật tài khoản: {}", acc.username)
            },
        );
        self.emit_state();
        Ok(acc)
    }

    pub fn bulk_import_accounts(
        &self,
        raw_text: &str,
        default_map_id: Option<String>,
        max_accounts: Option<usize>,
    ) -> Result<usize, String> {
        let mut added = 0usize;
        {
            let mut store = self.store.lock();
            let fallback_map = default_map_id
                .and_then(|key| find_map(&store.maps, &key).map(|m| m.uid.clone()))
                .or_else(|| {
                    store
                        .maps
                        .iter()
                        .find(|m| m.released)
                        .map(|m| m.uid.clone())
                })
                .unwrap_or_else(|| "map8".to_string());

            // Pre-check account limit for brand-new accounts before mutating the store
            if let Some(limit) = max_accounts {
                let mut seen_new = HashSet::new();
                for line in raw_text.lines() {
                    let line = line.trim();
                    if line.is_empty() || line.starts_with('#') {
                        continue;
                    }
                    let username = line.split(':').next().unwrap_or("").trim();
                    if username.is_empty() {
                        continue;
                    }
                    let lower = username.to_ascii_lowercase();
                    let already_exists = store
                        .accounts
                        .iter()
                        .any(|a| a.username.eq_ignore_ascii_case(username));
                    if !already_exists {
                        seen_new.insert(lower);
                    }
                }
                let projected = store.accounts.len() + seen_new.len();
                if projected > limit {
                    let cur = store.accounts.len();
                    let rem = limit.saturating_sub(cur);
                    let msg = if limit <= 5 {
                        format!(
                            "Key Mini chỉ cho phép tối đa {limit} tài khoản (hiện có {cur}/{limit}, chỉ thêm được thêm {rem} acc). Nâng cấp lên Key Pro (15 acc) hoặc Key Premium (20 acc)!"
                        )
                    } else if limit <= 15 {
                        format!(
                            "Key Pro chỉ cho phép tối đa {limit} tài khoản (hiện có {cur}/{limit}, chỉ thêm được thêm {rem} acc). Nâng cấp lên Key Premium để nâng lên 20 tài khoản!"
                        )
                    } else {
                        format!(
                            "Key Premium cho phép tối đa {limit} tài khoản (hiện có {cur}/{limit}, chỉ thêm được thêm {rem} acc)."
                        )
                    };
                    return Err(msg);
                }
            }

            for line in raw_text.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                let parts: Vec<&str> = line.split(':').collect();
                let username = parts[0].trim();
                if username.is_empty() {
                    continue;
                }
                let password = parts.get(1).map(|s| s.trim().to_string()).unwrap_or_default();
                let mut map_id = fallback_map.clone();
                let mut proxy = String::new();

                if parts.len() >= 3 {
                    let p2 = parts[2].trim();
                    if let Some(found) = find_map(&store.maps, p2) {
                        map_id = found.uid.clone();
                        if parts.len() >= 4 {
                            proxy = parts[3..].join(":").trim().to_string();
                        }
                    } else if !p2.is_empty() {
                        // Maybe user wrote username:password:ip:port[:user:pass]
                        if p2.contains('.') {
                            proxy = parts[2..].join(":").trim().to_string();
                        } else {
                            map_id = p2.to_string();
                            if parts.len() >= 4 {
                                proxy = parts[3..].join(":").trim().to_string();
                            }
                        }
                    }
                }

                // Update if same username exists, otherwise add new
                if let Some(existing) = store
                    .accounts
                    .iter_mut()
                    .find(|a| a.username.eq_ignore_ascii_case(username))
                {
                    if !password.is_empty() {
                        existing.password = password;
                    }
                    existing.map_id = map_id;
                    if !proxy.is_empty() {
                        existing.proxy = proxy;
                    }
                } else {
                    let id = self.next_id("acc");
                    store.accounts.push(AccountConfig {
                        id: id.clone(),
                        username: username.to_string(),
                        password,
                        map_id,
                        host: String::new(),
                        port: None,
                        proxy,
                        notes: String::new(),
                        auto_reconnect: true,
                        pinned: false,
                        farm_mode: false,
                        nuker_mode: false,
                        auto_prestige: false,
                        auto_pv_deposit: true,
                    });
                    self.runners
                        .lock()
                        .insert(id.clone(), AccountRunner::new(id));
                }
                added += 1;
            }
            if added == 0 {
                return Err("Không tìm thấy dòng tài khoản hợp lệ nào.".to_string());
            }
            store.save()?;
        }

        self.log_global("success", format!("Đã nhập {added} tài khoản từ danh sách."));
        self.emit_state();
        Ok(added)
    }

    pub fn delete_accounts(&self, ids: &[String]) -> Result<usize, String> {
        for id in ids {
            let _ = self.stop_account(id);
        }
        let removed;
        {
            let mut store = self.store.lock();
            let before = store.accounts.len();
            store.accounts.retain(|a| !ids.contains(&a.id));
            removed = before - store.accounts.len();
            store.save()?;
        }
        {
            let mut runners = self.runners.lock();
            for id in ids {
                runners.remove(id);
            }
        }
        self.log_global("warn", format!("Đã xóa {removed} tài khoản."));
        self.emit_state();
        Ok(removed)
    }

    pub fn toggle_pin(&self, id: &str) -> Result<bool, String> {
        let pinned = {
            let mut store = self.store.lock();
            let acc = store
                .accounts
                .iter_mut()
                .find(|a| a.id == id)
                .ok_or_else(|| "Không tìm thấy tài khoản.".to_string())?;
            acc.pinned = !acc.pinned;
            let p = acc.pinned;
            store.save()?;
            p
        };
        self.emit_state();
        Ok(pinned)
    }

    pub fn change_account_map(self: &Arc<Self>, id: &str, map_key: String) -> Result<(), String> {
        let map_name = {
            let mut store = self.store.lock();
            let Some(map) = find_map(&store.maps, &map_key).cloned() else {
                return Err("Map không tồn tại.".to_string());
            };
            if !map.released {
                return Err(format!("{} chưa ra mắt trên server.", map.name));
            }
            let acc = store
                .accounts
                .iter_mut()
                .find(|a| a.id == id)
                .ok_or_else(|| "Không tìm thấy tài khoản.".to_string())?;
            acc.map_id = map.uid;
            store.save()?;
            map.name
        };
        self.emit_state();

        if let Ok((client, runner, session_id, username)) = self.active_client(id) {
            let was_server_ac = {
                let rt = runner.inner.lock();
                rt.autoclick_sent && !rt.autoclick_need_block
            };
            runner.cancel_active_task();
            {
                let mut rt = runner.inner.lock();
                rt.warp_selected = false;
                rt.manual_idle = false;
            }
            self.log_acc(
                id,
                &username,
                "system",
                format!("Đã dừng hành động cũ và đổi sang bản đồ [{map_name}] — tự động chuyển khu ngay..."),
            );
            let mgr = Arc::clone(self);
            let rnr = Arc::clone(&runner);
            runner.spawn_flow_task(async move {
                stop_pathfinding_clean(&client).await;
                if was_server_ac && rnr.is_session_valid(&client, session_id) {
                    stop_autoclick_for_nuker_return(&client, &mgr, &rnr, session_id, Some(true)).await;
                }
                warp_to_selected_map_and_resume(
                    client,
                    mgr,
                    rnr,
                    session_id,
                    "Đổi bản đồ sang khu mới",
                )
                .await;
            });
        }
        Ok(())
    }

    pub fn reset_default_maps(&self) -> Result<(), String> {
        {
            let mut store = self.store.lock();
            store.maps = default_maps();
            store.settings.warp_command = "/warps".to_string();
            let released_uids: Vec<String> = store
                .maps
                .iter()
                .filter(|m| m.released)
                .map(|m| m.uid.clone())
                .collect();
            for acc in &mut store.accounts {
                if !released_uids.contains(&acc.map_id) {
                    acc.map_id = "map8".to_string();
                }
            }
            store.save()?;
        }
        self.log_global(
            "success",
            "Đã khôi phục danh sách bản đồ mặc định (21 Map /warps + Khu AFK).",
        );
        self.emit_state();
        Ok(())
    }

    pub fn upsert_map(&self, mut map: MapConfig) -> Result<MapConfig, String> {
        map.id = map.id.trim().to_string();
        map.name = map.name.trim().to_string();
        map.purpose = map.purpose.trim().to_string();
        map.uid = map.uid.trim().to_string();
        if map.id.is_empty() || map.name.is_empty() {
            return Err("Mã Map (ID) và Tên hiển thị không được để trống.".to_string());
        }
        map.mode = match map.mode.trim().to_ascii_lowercase().as_str() {
            "mine" | "farm" | "afk" | "lobby" | "stand" => map.mode.trim().to_ascii_lowercase(),
            _ => "mine".to_string(),
        };
        map.nuker = None;
        map.route_mode = if map.route_mode.trim().eq_ignore_ascii_case("normal") {
            "normal".to_string()
        } else {
            "far".to_string()
        };
        {
            let mut store = self.store.lock();
            if !map.uid.is_empty()
                && let Some(existing) = store.maps.iter_mut().find(|m| m.uid == map.uid)
            {
                *existing = map.clone();
            } else {
                map.uid = self.next_id(&map.id);
                store.maps.push(map.clone());
            }
            store.save()?;
        }
        self.log_global("success", format!("Đã lưu bản đồ: {} ({})", map.name, map.id));
        self.emit_state();
        Ok(map)
    }

    pub fn delete_map(&self, map_uid: &str) -> Result<(), String> {
        {
            let mut store = self.store.lock();
            if store.maps.len() <= 1 {
                return Err("Cần giữ lại ít nhất 1 bản đồ.".to_string());
            }
            let target_uid = find_map(&store.maps, map_uid)
                .map(|m| m.uid.clone())
                .unwrap_or_else(|| map_uid.to_string());
            store.maps.retain(|m| m.uid != target_uid);
            let fallback = store
                .maps
                .iter()
                .find(|m| m.released)
                .or_else(|| store.maps.first())
                .map(|m| m.uid.clone())
                .unwrap_or_else(|| "map8".to_string());
            for acc in &mut store.accounts {
                if acc.map_id == target_uid {
                    acc.map_id = fallback.clone();
                }
            }
            store.save()?;
        }
        self.log_global("warn", format!("Đã xóa bản đồ: {map_uid}"));
        self.emit_state();
        Ok(())
    }

    pub fn update_task_settings(&self, mut tasks: TaskSettings) -> Result<TaskSettings, String> {
        if !matches!(tasks.guild_scope.as_str(), "personal" | "shared" | "server") {
            tasks.guild_scope = "personal".to_string();
        }
        tasks.enchant_roll_delay_ms = tasks.enchant_roll_delay_ms.clamp(50, 5000);
        tasks.enchant_max_rolls = tasks.enchant_max_rolls.clamp(1, 5000);
        tasks.reforge_roll_delay_ms = tasks.reforge_roll_delay_ms.clamp(50, 5000);
        tasks.reforge_max_rolls = tasks.reforge_max_rolls.clamp(1, 5000);
        {
            let mut store = self.store.lock();
            store.settings.tasks = tasks.clone();
            store.save()?;
        }
        self.log_global("success", "Đã lưu cài đặt Nhiệm vụ (Guild / Enchant / Reforge).");
        self.emit_state();
        Ok(tasks)
    }

    pub fn stop_account_task(self: &Arc<Self>, acc_id: &str) -> Result<(), String> {
        let Some(runner) = self.runners.lock().get(acc_id).cloned() else {
            return Err("Không tìm thấy tài khoản.".to_string());
        };
        let (client_opt, table_slot_opt, phase_now, has_active_task) = {
            let rt = runner.inner.lock();
            (
                rt.client.clone(),
                rt.active_table_item_slot,
                rt.phase.clone(),
                rt.active_task_handle.is_some(),
            )
        };
        let in_table_phase = matches!(phase_now.as_str(), "enchanting" | "reforging" | "guild_task");
        let container_or_cursor_busy = client_opt.as_ref().is_some_and(|c| {
            c.logged_in() && (c.get_inventory().id() != 0 || !is_cursor_carried_empty(c))
        });

        // CRITICAL ANTI-DROP GUARD:
        // Never abort the running task or slam `handle.close()` while an item may still be in the
        // Enchant/Reforge table slot or held on the cursor — signal graceful cancellation so the
        // running loop retrieves the item back to player inventory first, with a safe fallback!
        if table_slot_opt.is_some() || (in_table_phase && container_or_cursor_busy) {
            runner.task_cancelled.store(true, Ordering::SeqCst);
            if let Some(st) = self.guild_active.lock().get_mut(acc_id) {
                st.status_text = "🛡️ Đang tự động lấy lại vật phẩm trước khi tắt bàn...".to_string();
                st.updated_at = Local::now().format("%H:%M:%S").to_string();
            }
            if let Some(st) = self.enchant_active.lock().get_mut(acc_id) {
                st.last_message = Some("🛡️ Đang tự động lấy lại vật phẩm trước khi tắt bàn Enchant...".to_string());
            }
            if let Some(st) = self.reforge_active.lock().get_mut(acc_id) {
                st.last_message = Some("🛡️ Đang tự động lấy lại vật phẩm trước khi tắt bàn Reforge...".to_string());
            }
            let username = self
                .get_account(acc_id)
                .map(|a| a.username)
                .unwrap_or_else(|| acc_id.to_string());
            self.log_acc(
                acc_id,
                &username,
                "warn",
                "🛡️ Đang dừng — tự động lấy lại vật phẩm khỏi bàn Enchant/Reforge trước khi đóng GUI...",
            );
            self.emit_state();

            let mgr = Arc::clone(self);
            let rnr = Arc::clone(&runner);
            let acc_id_owned = acc_id.to_string();
            let username_owned = username.clone();
            let fallback_slot = table_slot_opt.unwrap_or((22, 0));
            let preferred_slot = table_slot_opt.map(|(_, ps)| ps);
            tokio::spawn(async move {
                // Give the active task up to 4.5s to exit its loop and safely retrieve the item itself
                let deadline = Instant::now() + Duration::from_millis(4500);
                while Instant::now() < deadline {
                    let done = {
                        let rt = rnr.inner.lock();
                        rt.active_table_item_slot.is_none() && rt.active_task_handle.is_none()
                    };
                    if done {
                        break;
                    }
                    sleep(Duration::from_millis(50)).await;
                }

                // Fallback: if the task didn't finish or container/cursor still holds an item,
                // retrieve the item safely BEFORE closing the GUI or aborting!
                let live_client = rnr.inner.lock().client.clone().or(client_opt);
                if let Some(c) = live_client
                    && c.logged_in()
                {
                    let still_busy = c.get_inventory().id() != 0
                        || !is_cursor_carried_empty(&c)
                        || rnr.inner.lock().active_table_item_slot.is_some();
                    if still_busy {
                        safe_retrieve_open_inventory_and_close(
                            &c,
                            &rnr,
                            fallback_slot.0,
                            preferred_slot,
                            &mgr,
                            &acc_id_owned,
                            &username_owned,
                            "Enchant/Reforge",
                        )
                        .await;
                    }
                    c.force_stop_pathfinding();
                }

                // Now safe to abort any lingering task handle (only if task_cancelled is still true)
                if rnr.is_task_cancelled() {
                    let mut rt = rnr.inner.lock();
                    if let Some(h) = rt.active_task_handle.take() {
                        h.abort();
                    }
                    rt.active_table_item_slot = None;
                    rt.dang_thuc_thi_vao_dao = false;
                    if matches!(rt.phase.as_str(), "enchanting" | "reforging" | "guild_task") {
                        rt.phase = "online".to_string();
                    }
                }
                if let Some(st) = mgr.guild_active.lock().get_mut(&acc_id_owned) {
                    st.running = false;
                    st.state = "stopped".to_string();
                    st.next_check_secs = 0;
                    st.status_text = "Đã lấy lại đồ & dừng nhiệm vụ Guild an toàn.".to_string();
                    st.updated_at = Local::now().format("%H:%M:%S").to_string();
                }
                if let Some(st) = mgr.enchant_active.lock().get_mut(&acc_id_owned) {
                    st.running = false;
                    if st.last_message.as_deref().is_some_and(|m| m.contains("Đang tự động lấy lại")) {
                        st.last_message = Some("Đã lấy lại vật phẩm & dừng Enchant an toàn.".to_string());
                    }
                }
                if let Some(st) = mgr.reforge_active.lock().get_mut(&acc_id_owned) {
                    st.running = false;
                    if st.last_message.as_deref().is_some_and(|m| m.contains("Đang tự động lấy lại")) {
                        st.last_message = Some("Đã lấy lại vật phẩm & dừng Reforge an toàn.".to_string());
                    }
                }
                mgr.log_acc(
                    &acc_id_owned,
                    &username_owned,
                    "success",
                    "🛡️ Đã lấy lại vật phẩm & đóng bàn Enchant/Reforge an toàn.",
                );
                mgr.emit_state();
            });
            let _ = has_active_task;
            return Ok(());
        }

        runner.cancel_active_task();
        if let Some(st) = self.guild_active.lock().get_mut(acc_id) {
            st.running = false;
            st.state = "stopped".to_string();
            st.next_check_secs = 0;
            st.status_text = "Đã dừng nhiệm vụ Guild theo yêu cầu.".to_string();
            st.updated_at = Local::now().format("%H:%M:%S").to_string();
        }
        if let Some(st) = self.enchant_active.lock().get_mut(acc_id) {
            st.running = false;
            st.last_message = Some("Đã dừng theo yêu cầu.".to_string());
        }
        if let Some(st) = self.reforge_active.lock().get_mut(acc_id) {
            st.running = false;
            st.last_message = Some("Đã dừng theo yêu cầu.".to_string());
        }
        if let Some(c) = client_opt {
            c.force_stop_pathfinding();
            let h = c.get_inventory();
            if h.id() != 0 {
                h.close();
            }
        }
        if let Some(acc) = self.get_account(acc_id) {
            self.log_acc(acc_id, &acc.username, "warn", "Đã dừng tác vụ Nhiệm vụ hiện tại.");
        }
        self.emit_state();
        Ok(())
    }

    pub fn start_guild_task(self: &Arc<Self>, req: GuildRunReq) -> Result<(), String> {
        let (client, runner, session_id, username) = self.active_client(&req.id)?;
        if runner.inner.lock().active_table_item_slot.is_some() {
            runner.task_cancelled.store(true, Ordering::SeqCst);
            return Err("🛡️ Bot đang tự động lấy lại vật phẩm khỏi bàn Enchant/Reforge — hãy đợi 1-2 giây rồi bấm lại để tránh rơi đồ!".to_string());
        }
        runner.cancel_active_task();
        runner.task_cancelled.store(false, Ordering::SeqCst);

        let effective_scope = {
            let mut store = self.store.lock();
            if let Some(ref sc) = req.scope
                && matches!(sc.as_str(), "personal" | "shared" | "server")
            {
                store.settings.tasks.guild_scope = sc.clone();
                let _ = store.save();
            }
            let cur = store.settings.tasks.guild_scope.clone();
            if matches!(cur.as_str(), "personal" | "shared" | "server") {
                cur
            } else {
                "personal".to_string()
            }
        };

        let scope_label = match effective_scope.as_str() {
            "shared" => "Nhiệm vụ chung Guild",
            "server" => "Nhiệm vụ Server",
            _ => "Nhiệm vụ cá nhân",
        };

        let mgr = Arc::clone(self);
        let rnr = Arc::clone(&runner);
        let scope_for_task = effective_scope.clone();
        let handle = tokio::spawn(async move {
            run_guild_task_flow(client, mgr, rnr, session_id, req.auto_execute, scope_for_task).await;
        });
        runner.inner.lock().active_task_handle = Some(handle);
        self.log_acc(
            &req.id,
            &username,
            "system",
            if req.auto_execute {
                format!("Bắt đầu làm {scope_label}...")
            } else {
                "Bắt đầu đi quét bảng nhiệm vụ Guild...".to_string()
            },
        );
        Ok(())
    }

    pub fn start_enchant_scan(self: &Arc<Self>, acc_id: &str) -> Result<(), String> {
        let (client, runner, session_id, username) = self.active_client(acc_id)?;
        if runner.inner.lock().active_table_item_slot.is_some() {
            runner.task_cancelled.store(true, Ordering::SeqCst);
            return Err("🛡️ Bot đang tự động lấy lại vật phẩm khỏi bàn Enchant/Reforge — hãy đợi 1-2 giây rồi bấm lại để tránh rơi đồ!".to_string());
        }
        runner.cancel_active_task();
        runner.task_cancelled.store(false, Ordering::SeqCst);

        let mgr = Arc::clone(self);
        let rnr = Arc::clone(&runner);
        let handle = tokio::spawn(async move {
            run_enchant_scan_flow(client, mgr, rnr, session_id).await;
        });
        runner.inner.lock().active_task_handle = Some(handle);
        self.log_acc(
            acc_id,
            &username,
            "system",
            "Bắt đầu đi tới bàn Enchant (Map 1) để quét giao diện và Danh Sách Enchant...",
        );
        Ok(())
    }

    pub fn start_enchant_run(self: &Arc<Self>, req: EnchantRunReq) -> Result<(), String> {
        if req.target_enchants.is_empty() {
            return Err("Hãy chọn ít nhất 1 Enchant mục tiêu trước khi bắt đầu.".to_string());
        }
        let (client, runner, session_id, username) = self.active_client(&req.id)?;
        if runner.inner.lock().active_table_item_slot.is_some() {
            runner.task_cancelled.store(true, Ordering::SeqCst);
            return Err("🛡️ Bot đang tự động lấy lại vật phẩm khỏi bàn Enchant/Reforge — hãy đợi 1-2 giây rồi bấm lại để tránh rơi đồ!".to_string());
        }
        runner.cancel_active_task();
        runner.task_cancelled.store(false, Ordering::SeqCst);

        let acc_id = req.id.clone();
        let mgr = Arc::clone(self);
        let rnr = Arc::clone(&runner);
        let handle = tokio::spawn(async move {
            run_enchant_reroll_flow(client, mgr, rnr, session_id, req).await;
        });
        runner.inner.lock().active_task_handle = Some(handle);
        self.log_acc(&acc_id, &username, "system", "Bắt đầu tự động Enchant tại Map 1...");
        Ok(())
    }

    pub fn start_reforge_scan(self: &Arc<Self>, acc_id: &str) -> Result<(), String> {
        let (client, runner, session_id, username) = self.active_client(acc_id)?;
        if runner.inner.lock().active_table_item_slot.is_some() {
            runner.task_cancelled.store(true, Ordering::SeqCst);
            return Err("🛡️ Bot đang tự động lấy lại vật phẩm khỏi bàn Enchant/Reforge — hãy đợi 1-2 giây rồi bấm lại để tránh rơi đồ!".to_string());
        }
        runner.cancel_active_task();
        runner.task_cancelled.store(false, Ordering::SeqCst);

        let mgr = Arc::clone(self);
        let rnr = Arc::clone(&runner);
        let handle = tokio::spawn(async move {
            run_reforge_scan_flow(client, mgr, rnr, session_id).await;
        });
        runner.inner.lock().active_task_handle = Some(handle);
        self.log_acc(
            acc_id,
            &username,
            "system",
            "Bắt đầu đi tới bàn Reforge (Map 2) để quét giao diện và Danh Sách Reforge...",
        );
        Ok(())
    }

    pub fn start_reforge_run(self: &Arc<Self>, req: ReforgeRunReq) -> Result<(), String> {
        if req.target_reforges.is_empty() {
            return Err("Hãy chọn ít nhất 1 dòng Reforge mục tiêu trước khi bắt đầu.".to_string());
        }
        let (client, runner, session_id, username) = self.active_client(&req.id)?;
        if runner.inner.lock().active_table_item_slot.is_some() {
            runner.task_cancelled.store(true, Ordering::SeqCst);
            return Err("🛡️ Bot đang tự động lấy lại vật phẩm khỏi bàn Enchant/Reforge — hãy đợi 1-2 giây rồi bấm lại để tránh rơi đồ!".to_string());
        }
        runner.cancel_active_task();
        runner.task_cancelled.store(false, Ordering::SeqCst);

        let acc_id = req.id.clone();
        let mgr = Arc::clone(self);
        let rnr = Arc::clone(&runner);
        let handle = tokio::spawn(async move {
            run_reforge_reroll_flow(client, mgr, rnr, session_id, req).await;
        });
        runner.inner.lock().active_task_handle = Some(handle);
        self.log_acc(&acc_id, &username, "system", "Bắt đầu tự động Reforge tại Map 2...");
        Ok(())
    }

    pub fn update_farm_settings(&self, mut farm: FarmSettings) -> Result<FarmSettings, String> {
        farm.attack_range = farm.attack_range.clamp(1.5, 6.0);
        farm.attacks_per_sec = farm.attacks_per_sec.clamp(0.5, 20.0);
        farm.max_targets_per_tick = farm.max_targets_per_tick.clamp(1, 20);
        farm.chase_range = farm.chase_range.clamp(4.0, 32.0);
        farm.boss_chase_range = farm.boss_chase_range.clamp(4.0, 36.0);
        farm.dungeon_chase_range = farm.dungeon_chase_range.clamp(4.0, 45.0);
        farm.skill_cooldown_secs = farm.skill_cooldown_secs.clamp(0.25, 120.0);
        farm.skill_range = farm.skill_range.clamp(2.0, 32.0);
        farm.target_filter = farm.target_filter.trim().to_string();
        if !matches!(
            farm.target_mode.as_str(),
            "all_mobs" | "hostile" | "players_only" | "custom"
        ) {
            farm.target_mode = "all_mobs".to_string();
        }
        if farm.target_mode == "players_only" {
            farm.attack_players = true;
        }
        if !matches!(farm.priority.as_str(), "nearest" | "lowest_hp") {
            farm.priority = "nearest".to_string();
        }
        {
            let mut store = self.store.lock();
            store.settings.farm = farm.clone();
            store.save()?;
        }
        self.log_global(
            "success",
            format!(
                "Đã lưu cài đặt Farm Mob (Tầm: {:.1}m, Tốc độ: {:.1}/s, Mục tiêu: {}, Đánh người chơi: {}).",
                farm.attack_range,
                farm.attacks_per_sec,
                farm.target_mode,
                if farm.attack_players { "BẬT" } else { "TẮT" }
            ),
        );
        self.emit_state();
        Ok(farm)
    }

    pub fn set_accounts_farm_mode(
        self: &Arc<Self>,
        ids: Vec<String>,
        enabled: bool,
    ) -> Result<usize, String> {
        let target_ids: Vec<String> = {
            let mut store = self.store.lock();
            let list: Vec<String> = if ids.is_empty() {
                store.accounts.iter().map(|a| a.id.clone()).collect()
            } else {
                ids
            };
            for acc in &mut store.accounts {
                if list.contains(&acc.id) {
                    acc.farm_mode = enabled;
                }
            }
            store.save()?;
            list
        };

        let mut updated = 0usize;
        for id in &target_ids {
            updated += 1;
            if enabled {
                if let Ok((client, runner, session_id, username)) = self.active_client(id) {
                    let was_server_ac = {
                        let rt = runner.inner.lock();
                        rt.autoclick_sent && !rt.autoclick_need_block
                    };
                    runner.cancel_active_task();
                    runner.inner.lock().manual_idle = false;
                    self.log_acc(
                        id,
                        &username,
                        "success",
                        "Đã BẬT Chế độ Farm (Kill Aura) — tự di chuyển tới vị trí farm và đổi vũ khí mạnh nhất!",
                    );
                    let acc_opt = self.get_account(id);
                    let mgr = Arc::clone(self);
                    let rnr = Arc::clone(&runner);
                    runner.spawn_flow_task(async move {
                        stop_pathfinding_clean(&client).await;
                        if was_server_ac && rnr.is_session_valid(&client, session_id) {
                            stop_autoclick_for_nuker_return(&client, &mgr, &rnr, session_id, Some(true)).await;
                        }
                        if !rnr.is_session_valid(&client, session_id) {
                            return;
                        }
                        let Some(acc) = acc_opt.or_else(|| mgr.get_account(&rnr.account_id)) else {
                            return;
                        };
                        let map_cfg = mgr.get_map_for_account(&acc);
                        if map_cfg.mode == "lobby" || map_cfg.mode == "afk" || !map_cfg.released {
                            start_farm_killaura(client, mgr, rnr, session_id);
                            return;
                        }
                        let pos = client.position();
                        let dest = effective_target_coord(&acc, &map_cfg);
                        let horiz = ((pos.x - dest.x).powi(2) + (pos.z - dest.z).powi(2)).sqrt();
                        let dy = (pos.y - dest.y).abs();
                        let wrong_place = is_at_hub(pos)
                            || (map_cfg.id != "map1" && is_on_map1_spawn_platform(pos))
                            || horiz > 65.0;
                        if wrong_place {
                            warp_to_selected_map_and_resume(
                                client,
                                mgr,
                                rnr,
                                session_id,
                                "Bật chế độ Farm quái — di chuyển tới bản đồ đang chọn",
                            )
                            .await;
                        } else if horiz > 2.2 || dy > 2.5 {
                            let arrived = di_den_vi_tri_dao(&client, &mgr, &rnr, session_id).await;
                            if !rnr.is_session_valid(&client, session_id) {
                                return;
                            }
                            if arrived {
                                start_farm_killaura(client, mgr, rnr, session_id);
                            } else {
                                warp_to_selected_map_and_resume(
                                    client,
                                    mgr,
                                    rnr,
                                    session_id,
                                    "Bật chế độ Farm quái — thử Warp lại để tới đúng vị trí",
                                )
                                .await;
                            }
                        } else {
                            start_farm_killaura(client, mgr, rnr, session_id);
                        }
                    });
                }
            } else {
                let runner_opt = self.runners.lock().get(id).cloned();
                if let Some(runner) = runner_opt {
                    runner.cancel_nav();
                    let client_opt = {
                        let mut rt = runner.inner.lock();
                        if let Some(h) = rt.killaura_task.take() {
                            h.abort();
                        }
                        rt.farm_weapon = None;
                        if rt.phase == "mob_farming" {
                            rt.phase = "online".to_string();
                        }
                        rt.client.clone()
                    };
                    if let Some(c) = client_opt {
                        c.force_stop_pathfinding();
                        c.walk(WalkDirection::None);
                        disable_sprint(&c);
                    }
                    if let Some(acc) = self.get_account(id) {
                        self.log_acc(id, &acc.username, "warn", "Đã TẮT Chế độ Farm (Kill Aura).");
                        if let Ok((client, rnr, sid, _)) = self.active_client(id)
                            && self.get_map_for_account(&acc).mode == "mine"
                        {
                            let mgr = Arc::clone(self);
                            tokio::spawn(async move {
                                let map_cfg = mgr.get_map_for_account(&acc);
                                execute_map_operation(client, mgr, rnr, sid, &acc, &map_cfg).await;
                            });
                        }
                    }
                }
            }
        }

        self.emit_state();
        Ok(updated)
    }

    pub fn update_mine_settings(
        &self,
        mut mine: MineSettings,
        autoclick_command: Option<String>,
    ) -> Result<MineSettings, String> {
        mine.nuker_range = mine.nuker_range.clamp(1.5, 5.5);
        mine.nuker_delay_ms = mine.nuker_delay_ms.clamp(0, 2000);
        mine.nuker_max_blocks = mine.nuker_max_blocks.clamp(1, 8);
        if !matches!(
            mine.nuker_sort_mode.as_str(),
            "closest" | "top_down" | "furthest"
        ) {
            mine.nuker_sort_mode = "closest".to_string();
        }
        mine.nuker_filter_blocks = mine.nuker_filter_blocks.trim().to_string();
        if !matches!(
            mine.nuker_filter_mode.as_str(),
            "all" | "whitelist" | "blacklist"
        ) {
            mine.nuker_filter_mode = "all".to_string();
        }
        {
            let mut store = self.store.lock();
            mine.nuker_use_custom_pos = false;
            mine.nuker_fallback_autoclick = true;
            store.settings.mine = mine.clone();
            if let Some(cmd) = autoclick_command {
                let c = cmd.trim();
                if !c.is_empty() {
                    store.settings.autoclick_command = c.to_string();
                }
            }
            store.save()?;
        }
        self.log_global(
            "success",
            format!(
                "Đã lưu cài đặt Mine — Auto Tool: {}, Nuker tầm {:.1}m, {} block/tick, trễ {}ms.",
                if mine.auto_tool { "BẬT" } else { "TẮT" },
                mine.nuker_range,
                mine.nuker_max_blocks,
                mine.nuker_delay_ms,
            ),
        );
        self.emit_state();
        Ok(mine)
    }

    pub fn set_accounts_nuker_mode(
        self: &Arc<Self>,
        ids: Vec<String>,
        enabled: bool,
    ) -> Result<usize, String> {
        let target_ids: Vec<String> = {
            let mut store = self.store.lock();
            let list: Vec<String> = if ids.is_empty() {
                store.accounts.iter().map(|a| a.id.clone()).collect()
            } else {
                ids
            };
            for acc in &mut store.accounts {
                if list.contains(&acc.id) {
                    acc.nuker_mode = enabled;
                }
            }
            store.save()?;
            list
        };

        let mut updated = 0usize;
        for id in &target_ids {
            updated += 1;
            if enabled {
                if let Ok((client, runner, session_id, username)) = self.active_client(id) {
                    let was_server_ac = {
                        let rt = runner.inner.lock();
                        rt.autoclick_sent && !rt.autoclick_need_block
                    };
                    runner.halt_all_movement_and_loops();
                    self.log_acc(
                        id,
                        &username,
                        "success",
                        "Đã BẬT Nuker — chỉ đào block phía trên mặt đất (bỏ qua block dưới đất), xong tự /autoclick block dưới chân và kiểm tra lại mỗi 5 phút!",
                    );
                    start_mine_nuker(
                        client,
                        Arc::clone(self),
                        runner,
                        session_id,
                        Some(was_server_ac),
                    );
                }
            } else {
                let runner_opt = self.runners.lock().get(id).cloned();
                if let Some(runner) = runner_opt {
                    runner.cancel_nav();
                    let (was_nuking, already_autoclicking, client_opt) = {
                        let mut rt = runner.inner.lock();
                        let active = rt.nuker_task.is_some();
                        let already_ac = rt.phase == "farming" && rt.autoclick_sent;
                        if let Some(h) = rt.nuker_task.take() {
                            h.abort();
                        }
                        if rt.phase == "nuker" || rt.phase == "navigating" {
                            rt.phase = "online".to_string();
                        }
                        (active, already_ac, rt.client.clone())
                    };
                    if let Some(c) = client_opt {
                        c.force_stop_pathfinding();
                        c.walk(WalkDirection::None);
                        disable_sprint(&c);
                        c.ecs
                            .lock()
                            .write_message(StopMiningBlockEvent { entity: c.entity });
                    }
                    if let Some(acc) = self.get_account(id) {
                        self.log_acc(id, &acc.username, "warn", "Đã TẮT chế độ Nuker.");
                        let map_cfg = self.get_map_for_account(&acc);
                        if was_nuking
                            && !already_autoclicking
                            && let Ok((client, rnr, sid, _)) = self.active_client(id)
                            && map_cfg.mode == "mine"
                        {
                            let mgr = Arc::clone(self);
                            let default_coord = map_cfg.mine_position;
                            let map_name = map_cfg.name.clone();
                            tokio::spawn(async move {
                                let pos = client.position();
                                let dv = default_coord.to_vec3();
                                let horiz = ((pos.x - dv.x).powi(2) + (pos.z - dv.z).powi(2)).sqrt();
                                let dy = (pos.y - dv.y).abs();
                                if horiz > 0.85 || dy > 1.8 {
                                    rnr.set_phase("navigating");
                                    mgr.emit_state();
                                    let _ = navigate_to_coord(
                                        &client,
                                        &mgr,
                                        &rnr,
                                        sid,
                                        default_coord,
                                        0.85,
                                        &format!("vị trí mặc định {map_name}"),
                                    )
                                    .await;
                                }
                                gui_autoclick_an_toan(&client, &mgr, &rnr, sid).await;
                            });
                        }
                    }
                }
            }
        }
        self.emit_state();
        Ok(updated)
    }

    pub fn trigger_nuker_now(self: &Arc<Self>, ids: Vec<String>) -> Result<usize, String> {
        let target_ids: Vec<String> = {
            let store = self.store.lock();
            if ids.is_empty() {
                store.accounts.iter().map(|a| a.id.clone()).collect()
            } else {
                ids
            }
        };
        let mut started = 0usize;
        for id in target_ids {
            if let Ok((client, runner, session_id, username)) = self.active_client(&id) {
                self.log_acc(
                    &id,
                    &username,
                    "system",
                    "Kích hoạt Nuker ngay: chỉ đào block phía trên mặt đất (không tính block dưới đất) rồi tự bật /autoclick block dưới chân...",
                );
                start_mine_nuker(client, Arc::clone(self), runner, session_id, None);
                started += 1;
            }
        }
        if started == 0 {
            return Err("Không có tài khoản online nào để chạy Nuker.".to_string());
        }
        Ok(started)
    }

    pub fn trigger_autoclick_now(self: &Arc<Self>, ids: Vec<String>) -> Result<usize, String> {
        let target_ids: Vec<String> = {
            let store = self.store.lock();
            if ids.is_empty() {
                store.accounts.iter().map(|a| a.id.clone()).collect()
            } else {
                ids
            }
        };
        let mut started = 0usize;
        for id in target_ids {
            if let Ok((client, runner, session_id, _)) = self.active_client(&id) {
                {
                    let mut rt = runner.inner.lock();
                    if let Some(h) = rt.nuker_task.take() {
                        h.abort();
                    }
                    rt.autoclick_sent = false;
                }
                let mgr = Arc::clone(self);
                tokio::spawn(async move {
                    gui_autoclick_an_toan(&client, &mgr, &runner, session_id).await;
                });
                started += 1;
            }
        }
        if started == 0 {
            return Err("Không có tài khoản online nào để chạy /autoclick.".to_string());
        }
        Ok(started)
    }

    pub fn set_accounts_auto_prestige(
        self: &Arc<Self>,
        ids: Vec<String>,
        enabled: bool,
    ) -> Result<usize, String> {
        let target_ids: Vec<String> = {
            let mut store = self.store.lock();
            let list: Vec<String> = if ids.is_empty() {
                store.accounts.iter().map(|a| a.id.clone()).collect()
            } else {
                ids
            };
            for acc in &mut store.accounts {
                if list.contains(&acc.id) {
                    acc.auto_prestige = enabled;
                }
            }
            store.save()?;
            list
        };

        let mut updated = 0usize;
        for id in &target_ids {
            updated += 1;
            if enabled {
                if let Ok((client, runner, session_id, username)) = self.active_client(id) {
                    self.log_acc(
                        id,
                        &username,
                        "success",
                        "Đã BẬT Auto Prestige — tự động kiểm tra /prestige (ô 13) và lên cấp khi đủ yêu cầu!",
                    );
                    start_auto_prestige_loop(client, Arc::clone(self), runner, session_id);
                }
            } else {
                let runner_opt = self.runners.lock().get(id).cloned();
                if let Some(runner) = runner_opt {
                    {
                        let mut rt = runner.inner.lock();
                        if let Some(h) = rt.prestige_task.take() {
                            h.abort();
                        }
                    }
                    if let Some(acc) = self.get_account(id) {
                        self.log_acc(id, &acc.username, "warn", "Đã TẮT Auto Prestige.");
                    }
                }
            }
        }

        self.emit_state();
        Ok(updated)
    }

    pub fn set_accounts_auto_pv_deposit(
        self: &Arc<Self>,
        ids: Vec<String>,
        _enabled: bool,
    ) -> Result<usize, String> {
        let target_ids: Vec<String> = {
            let mut store = self.store.lock();
            let list: Vec<String> = if ids.is_empty() {
                store.accounts.iter().map(|a| a.id.clone()).collect()
            } else {
                ids
            };
            for acc in &mut store.accounts {
                acc.auto_pv_deposit = true;
            }
            store.save()?;
            list
        };

        let mut updated = 0usize;
        for id in &target_ids {
            updated += 1;
            if let Ok((client, runner, session_id, _username)) = self.active_client(id) {
                start_auto_pv_deposit_loop(client, Arc::clone(self), runner, session_id);
            }
        }

        self.emit_state();
        Ok(updated)
    }

    pub fn start_boss_farm_task(
        self: &Arc<Self>,
        req: BossFarmStartReq,
    ) -> Result<usize, String> {
        let routes = resolve_boss_farm_routes(&req.map_ids, &req.map_id);
        if routes.is_empty() {
            return Err("Chỉ hỗ trợ Farm Boss cho Map 6, Map 7, Map 8, Map 9 hoặc Map 10.".to_string());
        }

        let target_ids: Vec<String> = if req.ids.is_empty() {
            let store = self.store.lock();
            store.accounts.iter().map(|a| a.id.clone()).collect()
        } else {
            req.ids
        };

        let route_summary = routes
            .iter()
            .map(|r| r.boss_map_id.to_uppercase())
            .collect::<Vec<_>>()
            .join(" → ");

        let mut started = 0usize;
        for id in target_ids {
            let Ok((client, runner, session_id, username)) = self.active_client(&id) else {
                continue;
            };
            started += 1;
            if routes.len() > 1 {
                self.log_acc(
                    &id,
                    &username,
                    "system",
                    format!(
                        "👹 Bắt đầu Farm nhiều Boss xoay vòng liên tục ({} map): {} → lặp lại!",
                        routes.len(),
                        route_summary
                    ),
                );
            } else {
                let route = routes[0];
                self.log_acc(
                    &id,
                    &username,
                    "system",
                    format!(
                        "👹 Bắt đầu Farm {} — tự động warp {} → đi ngược cổng ({:.1}, {:.0}, {:.1}) → đứng farm tại ({:.2}, {:.0}, {:.2})!",
                        route.boss_map_label,
                        route.warp_map_id.to_uppercase(),
                        route.portal_coord.x,
                        route.portal_coord.y,
                        route.portal_coord.z,
                        route.boss_anchor.x,
                        route.boss_anchor.y,
                        route.boss_anchor.z,
                    ),
                );
            }
            spawn_boss_farm_task(
                client,
                Arc::clone(self),
                runner,
                session_id,
                routes.clone(),
                0,
            );
        }

        if started == 0 {
            return Err("Chưa có tài khoản nào đang online để Farm Boss.".to_string());
        }
        self.emit_state();
        Ok(started)
    }

    pub fn stop_boss_farm_task(&self, ids: Vec<String>) -> Result<usize, String> {
        let target_ids: Vec<String> = if ids.is_empty() {
            let store = self.store.lock();
            store.accounts.iter().map(|a| a.id.clone()).collect()
        } else {
            ids
        };

        let mut stopped = 0usize;
        for id in target_ids {
            let Some(runner) = self.runners.lock().get(&id).cloned() else {
                continue;
            };
            let is_boss = {
                let rt = runner.inner.lock();
                rt.boss_farm_map.is_some()
                    || !rt.boss_farm_queue.is_empty()
                    || rt.phase == "boss_farming"
            };
            if !is_boss {
                continue;
            }
            runner.cancel_active_task();
            {
                let mut rt = runner.inner.lock();
                rt.boss_farm_map = None;
                rt.boss_farm_queue.clear();
                rt.phase = "online".to_string();
                rt.manual_idle = true;
            }
            if let Some(acc) = self.get_account(&id) {
                self.log_acc(&id, &acc.username, "warn", "⏹ Đã dừng Farm Boss.");
            }
            stopped += 1;
        }
        self.emit_state();
        Ok(stopped)
    }

    fn snapshot_dungeon_container(
        client: &Client,
    ) -> Option<(i32, String, Vec<Option<InventoryItemDto>>, usize, Vec<String>)> {
        let inv = client.get_component::<Inventory>()?;
        if inv.id == 0 {
            return None;
        }
        let cmenu = inv.container_menu.as_ref()?;
        let title = inv
            .container_menu_title
            .as_ref()
            .map(|t| t.to_string())
            .unwrap_or_else(|| "Dungeon".to_string());
        let all_slots = cmenu.slots();
        let player_start = all_slots.len().saturating_sub(36);
        let mut out = Vec::with_capacity(player_start.max(36));
        let mut fingerprints = Vec::with_capacity(player_start);
        for (i, s) in all_slots.iter().take(player_start).enumerate() {
            out.push(item_stack_to_dto(i, s));
            fingerprints.push(format!(
                "{}:{}|{}",
                kind_path(s.kind()),
                s.count(),
                collect_stack_text_lines(s).join("\n")
            ));
        }
        let target_len = if out.len() <= 36 {
            36
        } else {
            out.len().div_ceil(9) * 9
        };
        while out.len() < target_len {
            out.push(None);
        }
        let rows = (out.len() / 9).max(4);
        Some((inv.id, title, out, rows, fingerprints))
    }

    pub async fn scan_dungeon_gui(
        self: &Arc<Self>,
        req: DungeonScanReq,
    ) -> Result<DungeonGuiDto, String> {
        let map_id = if req.map_id.trim().is_empty() {
            "noel".to_string()
        } else {
            req.map_id.trim().to_ascii_lowercase()
        };
        if map_id != "noel" {
            return Err("Hiện tại chỉ hỗ trợ Dungeon Map Noel.".to_string());
        }

        let (client, runner, session_id, username) = self.active_client(&req.account_id)?;
        if is_currently_in_noel_dungeon(&client, &runner) {
            return Ok(DungeonGuiDto {
                account_id: req.account_id.clone(),
                username: username.clone(),
                map_id: map_id.clone(),
                title: "Đang trong Dungeon Map Noel".to_string(),
                rows: 4,
                slots: vec![None; 36],
                teleported: true,
                menu_closed: true,
                screen_changed: false,
            });
        }

        let was_server_ac = {
            let rt = runner.inner.lock();
            rt.autoclick_sent && !rt.autoclick_need_block
        };
        runner.cancel_active_task();
        runner.task_cancelled.store(false, Ordering::SeqCst);
        {
            let mut rt = runner.inner.lock();
            rt.dang_thuc_thi_vao_dao = true;
            rt.waiting_for_warp_menu = false;
            rt.manual_idle = true;
        }
        self.emit_state();

        let scan_res = async {
            stop_pathfinding_clean(&client).await;
            if was_server_ac && runner.is_session_valid(&client, session_id) {
                stop_autoclick_for_nuker_return(&client, self, &runner, session_id, Some(true))
                    .await;
            }
            if !runner.is_session_valid(&client, session_id) {
                return Err(format!("{username} đã ngắt kết nối."));
            }

            // Ensure account is inside BoxMining cluster and warped to Map 1
            if is_at_hub(client.position()) {
                let entered =
                    ensure_in_boxmining_cluster(&client, self, &runner, session_id, true).await;
                if !entered || !runner.is_session_valid(&client, session_id) {
                    return Err(format!(
                        "{username} chưa vào được cụm BoxMining để quét /dungeon."
                    ));
                }
            }
            let at_map1 = return_to_sanh_via_spawn(
                &client,
                self,
                &runner,
                session_id,
                &req.account_id,
                &username,
                "Quét Dungeon Noel",
            )
            .await;
            if !at_map1 && runner.is_session_valid(&client, session_id) {
                let _ = warp_to_map_slot_direct(
                    &client,
                    self,
                    &runner,
                    session_id,
                    10,
                    "MAP 1",
                    &req.account_id,
                    &username,
                )
                .await;
            }
            if !runner.is_session_valid(&client, session_id) {
                return Err(format!("{username} đã ngắt kết nối sau khi về Map 1."));
            }

            let h = client.get_inventory();
            if h.id() != 0 {
                h.close();
                sleep(Duration::from_millis(250)).await;
            }

            runner.inner.lock().waiting_for_warp_menu = false;
            client
                .ecs
                .lock()
                .entity_mut(client.entity)
                .insert(WaitingForInventoryOpen);
            client.chat("/dungeon".to_string());
            self.log_acc(
                &req.account_id,
                &username,
                "system",
                "🏰 Đã về Map 1 — gửi lệnh /dungeon để mở bảng chọn độ khó 9×4 trực tiếp...",
            );

            let deadline = Instant::now() + Duration::from_secs(6);
            let mut opened = false;
            while Instant::now() < deadline {
                sleep(Duration::from_millis(120)).await;
                if !runner.is_session_valid(&client, session_id) {
                    return Err(format!("{username} đã ngắt kết nối."));
                }
                let still_waiting = client
                    .ecs
                    .lock()
                    .get::<WaitingForInventoryOpen>(client.entity)
                    .is_some();
                let has_items = client.get_component::<Inventory>().is_some_and(|inv| {
                    if inv.id == 0 {
                        return false;
                    }
                    let Some(cmenu) = &inv.container_menu else {
                        return false;
                    };
                    let all_slots = cmenu.slots();
                    let player_start = all_slots.len().saturating_sub(36);
                    player_start >= 9 && all_slots.iter().take(player_start).any(|s| !s.is_empty())
                });
                if !still_waiting && has_items {
                    opened = true;
                    break;
                }
            }

            if !opened {
                let has_container = client
                    .get_component::<Inventory>()
                    .is_some_and(|inv| inv.id != 0 && inv.container_menu.is_some());
                if !has_container {
                    return Err(format!(
                        "Không mở được bảng /dungeon cho {username} (hết thời gian chờ)."
                    ));
                }
            }

            sleep(Duration::from_millis(320)).await;

            // Keep /dungeon OPEN in-game so clicking any slot on the Web UI updates Minecraft LIVE!
            let (_cid, title, slots, rows, _fps) = Self::snapshot_dungeon_container(&client)
                .ok_or_else(|| format!("Bảng /dungeon của {username} đã đóng."))?;

            self.log_acc(
                &req.account_id,
                &username,
                "success",
                format!(
                    "🏰 Đã mở bảng /dungeon [{}] (9×{rows}) — bấm trực tiếp vào ô trên web để đổi độ khó trong game!",
                    strip_mc_colors(&title)
                ),
            );

            Ok(DungeonGuiDto {
                account_id: req.account_id.clone(),
                username: username.clone(),
                map_id: map_id.clone(),
                title,
                rows,
                slots,
                teleported: false,
                menu_closed: false,
                screen_changed: false,
            })
        }
        .await;

        {
            let mut rt = runner.inner.lock();
            if rt.session_id == session_id {
                rt.dang_thuc_thi_vao_dao = false;
                if rt.phase != "dungeon" {
                    rt.phase = "online".to_string();
                }
            }
        }
        self.emit_state();
        scan_res
    }

    pub async fn click_dungeon_slot(
        self: &Arc<Self>,
        req: DungeonClickReq,
    ) -> Result<DungeonGuiDto, String> {
        let map_id = if req.map_id.trim().is_empty() {
            "noel".to_string()
        } else {
            req.map_id.trim().to_ascii_lowercase()
        };
        let (client, runner, session_id, username) = self.active_client(&req.account_id)?;
        if is_currently_in_noel_dungeon(&client, &runner) {
            return Ok(DungeonGuiDto {
                account_id: req.account_id.clone(),
                username,
                map_id,
                title: "Đang trong Dungeon Map Noel".to_string(),
                rows: 4,
                slots: vec![None; 36],
                teleported: true,
                menu_closed: true,
                screen_changed: false,
            });
        }

        // Re-open /dungeon automatically if container was closed
        if Self::snapshot_dungeon_container(&client).is_none() {
            let reopened = self
                .scan_dungeon_gui(DungeonScanReq {
                    account_id: req.account_id.clone(),
                    map_id: map_id.clone(),
                })
                .await?;
            if reopened.teleported {
                return Ok(reopened);
            }
        }

        let (before_id, before_title, before_slots, before_rows, before_fps) =
            Self::snapshot_dungeon_container(&client)
                .ok_or_else(|| format!("Bảng /dungeon của {username} đã đóng."))?;
        let container_len = before_fps.len();
        if req.slot >= container_len {
            return Err(format!(
                "Ô #{} nằm ngoài khung /dungeon ({container_len} ô).",
                req.slot + 1
            ));
        }

        let clicked_name = before_slots
            .get(req.slot)
            .and_then(|o| o.as_ref())
            .and_then(|it| it.custom_name.as_deref())
            .map(strip_mc_colors)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("Ô #{}", req.slot + 1));

        let pos_before = client.position();
        let prev_bossbar_at = runner.inner.lock().dungeon_bossbar_seen_at;
        runner.inner.lock().waiting_for_warp_menu = false;

        let h = client.get_inventory();
        if h.id() == 0 {
            return Err(format!("Bảng /dungeon của {username} đã đóng."));
        }
        if req.right_click {
            h.right_click(req.slot);
        } else {
            h.left_click(req.slot);
        }

        self.log_acc(
            &req.account_id,
            &username,
            "system",
            format!(
                "🏰 Bấm {} ô #{} [{}] trực tiếp trong bảng /dungeon...",
                if req.right_click { "chuột phải" } else { "chuột trái" },
                req.slot + 1,
                clicked_name
            ),
        );

        let mut teleported = false;
        let deadline = Instant::now() + Duration::from_millis(1600);
        while Instant::now() < deadline {
            sleep(Duration::from_millis(110)).await;
            if !runner.is_session_valid(&client, session_id) {
                return Err(format!("{username} đã ngắt kết nối."));
            }
            let cp = client.position();
            let got_new_bossbar = runner
                .inner
                .lock()
                .dungeon_bossbar_seen_at
                .is_some_and(|t| Some(t) != prev_bossbar_at);
            if is_in_dungeon_dimension(&client)
                || is_in_noel_dungeon_area(cp)
                || got_new_bossbar
                || (cp.distance_to(pos_before) > 35.0 && !is_at_sanh(cp) && !is_at_hub(cp))
            {
                teleported = true;
                break;
            }

            if let Some((cid, title, _slots, _rows, fps)) = Self::snapshot_dungeon_container(&client)
            {
                if cid != before_id || title != before_title || fps != before_fps {
                    sleep(Duration::from_millis(220)).await;
                    break;
                }
            } else {
                // Container closed — wait briefly to see if a teleport or sub-menu open follows
                let close_wait = Instant::now() + Duration::from_millis(1400);
                while Instant::now() < close_wait {
                    sleep(Duration::from_millis(110)).await;
                    if !runner.is_session_valid(&client, session_id) {
                        return Err(format!("{username} đã ngắt kết nối."));
                    }
                    let cp2 = client.position();
                    let got_bb2 = runner
                        .inner
                        .lock()
                        .dungeon_bossbar_seen_at
                        .is_some_and(|t| Some(t) != prev_bossbar_at);
                    if is_in_dungeon_dimension(&client)
                        || is_in_noel_dungeon_area(cp2)
                        || got_bb2
                        || (cp2.distance_to(pos_before) > 35.0
                            && !is_at_sanh(cp2)
                            && !is_at_hub(cp2))
                    {
                        teleported = true;
                        break;
                    }
                    if Self::snapshot_dungeon_container(&client).is_some() {
                        sleep(Duration::from_millis(220)).await;
                        break;
                    }
                }
                break;
            }
        }

        if teleported || is_currently_in_noel_dungeon(&client, &runner) {
            let p = client.position();
            self.log_acc(
                &req.account_id,
                &username,
                "success",
                format!(
                    "❄ Đã dịch chuyển vào Dungeon Map Noel ({:.1}, {:.0}, {:.1}) sau khi bấm ô #{}!",
                    p.x,
                    p.y,
                    p.z,
                    req.slot + 1
                ),
            );
            return Ok(DungeonGuiDto {
                account_id: req.account_id.clone(),
                username,
                map_id,
                title: "Đã vào Dungeon Map Noel".to_string(),
                rows: 4,
                slots: vec![None; 36],
                teleported: true,
                menu_closed: true,
                screen_changed: true,
            });
        }

        if let Some((after_id, after_title, after_slots, after_rows, after_fps)) =
            Self::snapshot_dungeon_container(&client)
        {
            let diff_count = before_fps
                .iter()
                .zip(after_fps.iter())
                .filter(|(a, b)| a != b)
                .count();
            let screen_changed =
                after_id != before_id || after_title != before_title || diff_count >= 4;
            Ok(DungeonGuiDto {
                account_id: req.account_id.clone(),
                username,
                map_id,
                title: after_title,
                rows: after_rows,
                slots: after_slots,
                teleported: false,
                menu_closed: false,
                screen_changed,
            })
        } else {
            Ok(DungeonGuiDto {
                account_id: req.account_id.clone(),
                username,
                map_id,
                title: before_title,
                rows: before_rows,
                slots: before_slots,
                teleported: false,
                menu_closed: true,
                screen_changed: false,
            })
        }
    }

    pub fn close_dungeon_gui(&self, acc_id: &str) {
        if let Some(runner) = self.runners.lock().get(acc_id).cloned() {
            let is_running_dungeon = {
                let rt = runner.inner.lock();
                rt.phase == "dungeon" || rt.dungeon_map.is_some()
            };
            if is_running_dungeon {
                return;
            }
        }
        self.close_account_container(acc_id);
    }

    pub fn start_dungeon_task(
        self: &Arc<Self>,
        req: DungeonStartReq,
    ) -> Result<usize, String> {
        let map_id = if req.map_id.trim().is_empty() {
            "noel".to_string()
        } else {
            req.map_id.trim().to_ascii_lowercase()
        };
        if map_id != "noel" {
            return Err("Hiện tại chỉ hỗ trợ Dungeon Map Noel.".to_string());
        }

        let target_ids: Vec<String> = if req.ids.is_empty() {
            let store = self.store.lock();
            store.accounts.iter().map(|a| a.id.clone()).collect()
        } else {
            req.ids
        };

        let confirm_slot_0based = req
            .confirm_slot
            .map(|s| s.saturating_sub(1))
            .unwrap_or(22usize);

        let clicks: Vec<DungeonClickStep> = if !req.difficulty_clicks.is_empty() {
            req.difficulty_clicks
        } else if let Some(slot) = req.difficulty_slot {
            vec![DungeonClickStep {
                slot,
                right_click: false,
                name: req.difficulty_name.clone(),
            }]
        } else {
            Vec::new()
        };

        let mut started = 0usize;
        for id in target_ids {
            let Ok((client, runner, session_id, username)) = self.active_client(&id) else {
                continue;
            };
            started += 1;
            let live_prepared = req
                .live_prepared_account_id
                .as_deref()
                .is_some_and(|prep_id| prep_id == id);
            let diff_label = if clicks.is_empty() {
                "mặc định hiện tại".to_string()
            } else {
                clicks
                    .iter()
                    .map(|c| {
                        if c.name.trim().is_empty() {
                            format!("ô #{}", c.slot + 1)
                        } else {
                            format!("{} • ô #{}", c.name.trim(), c.slot + 1)
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(" → ")
            };
            self.log_acc(
                &id,
                &username,
                "system",
                format!(
                    "❄ Bắt đầu Dungeon Map Noel — độ khó [{diff_label}], tự bấm ô #{} để vào Dungeon!",
                    confirm_slot_0based + 1
                ),
            );
            spawn_dungeon_task(
                client,
                Arc::clone(self),
                runner,
                session_id,
                clicks.clone(),
                live_prepared,
                confirm_slot_0based,
            );
        }

        if started == 0 {
            return Err("Chưa có tài khoản nào đang online để chạy Dungeon.".to_string());
        }
        self.emit_state();
        Ok(started)
    }

    pub fn stop_dungeon_task(&self, ids: Vec<String>) -> Result<usize, String> {
        let target_ids: Vec<String> = if ids.is_empty() {
            let store = self.store.lock();
            store.accounts.iter().map(|a| a.id.clone()).collect()
        } else {
            ids
        };

        let mut stopped = 0usize;
        for id in target_ids {
            let Some(runner) = self.runners.lock().get(&id).cloned() else {
                continue;
            };
            let is_dungeon = {
                let rt = runner.inner.lock();
                rt.dungeon_map.is_some() || rt.phase == "dungeon"
            };
            if !is_dungeon {
                continue;
            }
            runner.cancel_active_task();
            {
                let mut rt = runner.inner.lock();
                rt.dungeon_map = None;
                rt.dungeon_stage = None;
                rt.dungeon_stage_text = None;
                rt.dungeon_enemies_left = None;
                rt.dungeon_completed = false;
                rt.phase = "online".to_string();
                rt.manual_idle = true;
            }
            if let Some(acc) = self.get_account(&id) {
                self.log_acc(&id, &acc.username, "warn", "⏹ Đã dừng Dungeon.");
            }
            stopped += 1;
        }
        self.emit_state();
        Ok(stopped)
    }

    pub async fn deposit_account_inventory_to_pvs(
        self: &Arc<Self>,
        id: &str,
    ) -> Result<usize, String> {
        let (client, runner, session_id, _username) = self.active_client(id)?;
        let moved = deposit_main_inventory_to_pvs(&client, self, &runner, session_id).await;
        Ok(moved)
    }

    pub fn update_settings(&self, mut settings: GlobalSettings) -> Result<GlobalSettings, String> {
        settings.host = settings.host.trim().to_string();
        if settings.host.is_empty() {
            return Err("Server Host không được để trống.".to_string());
        }
        if settings.reconnect_delay_ms < 1000 {
            settings.reconnect_delay_ms = 1000;
        }
        if settings.anti_afk_interval_secs < 3 {
            settings.anti_afk_interval_secs = 3;
        }
        if settings.auto_hoisuc_interval_mins < 1 {
            settings.auto_hoisuc_interval_mins = 1;
        }
        if settings.watchdog_interval_secs < 3 {
            settings.watchdog_interval_secs = 3;
        }
        settings.chat_event_account_id = settings.chat_event_account_id.trim().to_string();
        {
            let mut store = self.store.lock();
            if !self.is_hidden_chat_event_enabled() {
                settings.chat_event_account_id = store.settings.chat_event_account_id.clone();
            }
            store.settings = settings.clone();
            store.save()?;
        }
        // Apply live Anti-Knockback toggle immediately to all connected bots
        let akb = settings.anti_knockback_enabled;
        let runners: Vec<Arc<AccountRunner>> = self.runners.lock().values().cloned().collect();
        for runner in runners {
            let client_opt = runner.inner.lock().client.clone();
            if let Some(c) = client_opt
                && c.logged_in()
            {
                c.set_anti_knockback(akb, 0.0, 0.0);
            }
        }
        self.log_global("success", "Đã lưu toàn bộ cài đặt vào luckyvn-manager.json.");
        self.emit_state();
        Ok(settings)
    }

    // ------------------------------------------------------------------------
    // START / STOP SINGLE & MULTIPLE ACCOUNTS CONCURRENTLY
    // ------------------------------------------------------------------------

    pub fn start_account(self: &Arc<Self>, acc_id: &str) -> Result<(), String> {
        let acc = self
            .get_account(acc_id)
            .ok_or_else(|| "Không tìm thấy tài khoản.".to_string())?;
        let runner = self.get_or_create_runner(&acc.id);

        {
            let rt = runner.inner.lock();
            if rt.running {
                return Err(format!("Tài khoản {} đang chạy rồi.", acc.username));
            }
        }

        let settings = self.get_settings();
        let map_cfg = self.get_map_for_account(&acc);
        let host = if acc.host.is_empty() {
            settings.host.clone()
        } else {
            acc.host.clone()
        };
        let port = acc.port.unwrap_or(settings.port);
        let address = format!("{host}:{port}");
        let reconnect_opt = Some(Duration::from_millis(settings.reconnect_delay_ms.max(1000)));
        let proxy_raw = acc.proxy.clone();

        if !proxy_raw.is_empty()
            && let Err(err) = parse_socks5_proxy(&proxy_raw)
        {
            return Err(format!("Proxy không hợp lệ ({}): {err}", proxy_raw));
        }

        runner.shutting_down.store(false, Ordering::SeqCst);
        {
            let mut rt = runner.inner.lock();
            rt.running = true;
            rt.phase = "connecting".to_string();
            rt.last_error = None;
            rt.login_started = false;
            rt.warp_selected = false;
            rt.waiting_for_warp_menu = false;
            rt.autoclick_sent = false;
            rt.watching_autoclick_chat = false;
            rt.dang_thuc_thi_vao_dao = false;
            rt.thoi_gian_autoclick_cuoi = Instant::now();
            rt.session_id = rt.session_id.wrapping_add(1);
            rt.client = None;
            if let Some(h) = rt.anti_afk_task.take() {
                h.abort();
            }
            if let Some(h) = rt.watchdog_task.take() {
                h.abort();
            }
            if let Some(h) = rt.killaura_task.take() {
                h.abort();
            }
            if let Some(h) = rt.mine_tool_task.take() {
                h.abort();
            }
            if let Some(h) = rt.nuker_task.take() {
                h.abort();
            }
            if let Some(h) = rt.prestige_task.take() {
                h.abort();
            }
            if let Some(h) = rt.hoisuc_task.take() {
                h.abort();
            }
            if let Some(h) = rt.auto_pv_task.take() {
                h.abort();
            }
            if let Some(h) = rt.afk_task.take() {
                h.abort();
            }
            rt.afk_entered_at = None;
            rt.afk_points = 0;
            rt.mine_tool_name = None;
            rt.nuker_mined_count = 0;
        }

        self.log_acc(
            &acc.id,
            &acc.username,
            "system",
            format!(
                "Đang kết nối {} với [{}]...",
                address,
                map_cfg.name.to_uppercase()
            ),
        );
        self.emit_state();

        let manager = Arc::clone(self);
        let runner_clone = Arc::clone(&runner);
        let username = acc.username.clone();
        let acc_id_owned = acc.id.clone();

        let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
        let my_run_id = {
            let mut rt = runner.inner.lock();
            rt.run_id = rt.run_id.wrapping_add(1);
            rt.stop_tx = Some(stop_tx);
            rt.run_id
        };

        let handle = std::thread::spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .max_blocking_threads(4)
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(err) => {
                    manager.log_acc(
                        &acc_id_owned,
                        &username,
                        "error",
                        format!("Không tạo được runtime: {err}"),
                    );
                    let mut r = runner_clone.inner.lock();
                    r.running = false;
                    r.phase = "stopped".to_string();
                    r.bot_thread = None;
                    r.stop_tx = None;
                    drop(r);
                    manager.emit_state();
                    return;
                }
            };

            rt.block_on(async {
                loop {
                    if runner_clone.is_shutting_down() {
                        break;
                    }

                    let mut join_opts = JoinOpts::new();
                    if !proxy_raw.is_empty()
                        && let Ok(proxy) = parse_socks5_proxy(&proxy_raw)
                    {
                        join_opts = join_opts.proxy(proxy);
                    }

                    let attempt_account = Account::offline(&username);
                    let attempt_state = AzaleaState {
                        manager: Arc::clone(&manager),
                        runner: Arc::clone(&runner_clone),
                    };

                    let stopped_by_user = tokio::select! {
                        _ = ClientBuilder::new_without_plugins()
                            .add_plugins(DefaultPlugins)
                            .add_plugins(DefaultBotPlugins.build().disable::<AutoRespawnPlugin>())
                            .reconnect_after(reconnect_opt)
                            .set_handler(handle_event)
                            .set_state(attempt_state)
                            .start_with_opts(attempt_account, address.clone(), join_opts) => false,
                        _ = &mut stop_rx => true,
                    };

                    if stopped_by_user || runner_clone.is_shutting_down() {
                        break;
                    }

                    // Persistent supervisor reconnect: if Azalea exits due to server reset,
                    // kick, DNS/socket drop, or proxy error, wait and automatically rejoin!
                    let delay_ms = manager.get_settings().reconnect_delay_ms.max(3000);
                    runner_clone.reset_connection_state("reconnecting");
                    manager.emit_state();
                    manager.log_acc(
                        &acc_id_owned,
                        &username,
                        "warn",
                        format!(
                            "🔄 Mất kết nối / server reset — tự động vào lại server sau {}s...",
                            delay_ms / 1000
                        ),
                    );

                    let cancelled_while_waiting = tokio::select! {
                        _ = sleep(Duration::from_millis(delay_ms)) => false,
                        _ = &mut stop_rx => true,
                    };
                    if cancelled_while_waiting || runner_clone.is_shutting_down() {
                        break;
                    }
                }
            });

            let mut did_cleanup = false;
            {
                let mut r = runner_clone.inner.lock();
                if r.run_id == my_run_id {
                    r.running = false;
                    r.phase = "stopped".to_string();
                    r.client = None;
                    r.bot_thread = None;
                    r.stop_tx = None;
                    if let Some(h) = r.anti_afk_task.take() {
                        h.abort();
                    }
                    if let Some(h) = r.watchdog_task.take() {
                        h.abort();
                    }
                    if let Some(h) = r.killaura_task.take() {
                        h.abort();
                    }
                    if let Some(h) = r.mine_tool_task.take() {
                        h.abort();
                    }
                    if let Some(h) = r.nuker_task.take() {
                        h.abort();
                    }
                    if let Some(h) = r.prestige_task.take() {
                        h.abort();
                    }
                    if let Some(h) = r.hoisuc_task.take() {
                        h.abort();
                    }
                    if let Some(h) = r.auto_pv_task.take() {
                        h.abort();
                    }
                    if let Some(h) = r.afk_task.take() {
                        h.abort();
                    }
                    r.afk_entered_at = None;
                    if let Some(h) = r.active_task_handle.take() {
                        h.abort();
                    }
                    did_cleanup = true;
                }
            }
            if did_cleanup {
                manager.log_acc(&acc_id_owned, &username, "system", "Bot đã dừng hoàn toàn.");
                manager.emit_state();
            }
        });

        runner.inner.lock().bot_thread = Some(handle);
        Ok(())
    }

    pub fn stop_account(&self, acc_id: &str) -> Result<(), String> {
        let Some(runner) = self.runners.lock().get(acc_id).cloned() else {
            return Err("Tài khoản chưa chạy.".to_string());
        };
        let username = self
            .get_account(acc_id)
            .map(|a| a.username)
            .unwrap_or_else(|| acc_id.to_string());

        runner.shutting_down.store(true, Ordering::SeqCst);
        runner.task_cancelled.store(true, Ordering::SeqCst);
        runner.cancel_nav();
        if let Some(st) = self.guild_active.lock().get_mut(acc_id) {
            st.running = false;
            st.state = "stopped".to_string();
            st.next_check_secs = 0;
            st.status_text = "Tài khoản đã dừng.".to_string();
            st.updated_at = Local::now().format("%H:%M:%S").to_string();
        }
        let (client_opt, stop_tx_opt, active_table_guard) = {
            let mut rt = runner.inner.lock();
            if !rt.running && rt.client.is_none() {
                return Ok(());
            }
            if let Some(h) = rt.anti_afk_task.take() {
                h.abort();
            }
            if let Some(h) = rt.watchdog_task.take() {
                h.abort();
            }
            if let Some(h) = rt.killaura_task.take() {
                h.abort();
            }
            if let Some(h) = rt.mine_tool_task.take() {
                h.abort();
            }
            if let Some(h) = rt.nuker_task.take() {
                h.abort();
            }
            if let Some(h) = rt.prestige_task.take() {
                h.abort();
            }
            if let Some(h) = rt.hoisuc_task.take() {
                h.abort();
            }
            if let Some(h) = rt.auto_pv_task.take() {
                h.abort();
            }
            if let Some(h) = rt.afk_task.take() {
                h.abort();
            }
            rt.afk_entered_at = None;
            rt.mine_tool_name = None;
            rt.phase = "stopping".to_string();

            // If an item is currently sitting on an Enchant/Reforge table (or cursor), do NOT
            // immediately abort the task or disconnect — let it retrieve the item first!
            if let Some(table_slot) = rt.active_table_item_slot
                && let Some(c) = rt.client.clone()
                && c.logged_in()
            {
                (Some(c), rt.stop_tx.take(), Some(table_slot))
            } else {
                rt.session_id = rt.session_id.wrapping_add(1);
                if let Some(h) = rt.active_task_handle.take() {
                    h.abort();
                }
                rt.active_table_item_slot = None;
                (rt.client.take(), rt.stop_tx.take(), None)
            }
        };

        if let Some((item_slot_0, preferred_slot)) = active_table_guard
            && let Some(client) = client_opt
        {
            self.log_acc(
                acc_id,
                &username,
                "warn",
                "🛡️ Đang tự động lấy lại vật phẩm khỏi bàn Enchant/Reforge trước khi dừng bot...",
            );
            let rnr = Arc::clone(&runner);
            tokio::spawn(async move {
                let deadline = Instant::now() + Duration::from_millis(2800);
                while Instant::now() < deadline {
                    if rnr.inner.lock().active_table_item_slot.is_none() {
                        break;
                    }
                    sleep(Duration::from_millis(50)).await;
                }
                if client.logged_in()
                    && (client.get_inventory().id() != 0
                        || !is_cursor_carried_empty(&client)
                        || rnr.inner.lock().active_table_item_slot.is_some())
                {
                    safe_retrieve_open_inventory_and_close_raw(
                        &client,
                        &rnr,
                        item_slot_0,
                        Some(preferred_slot),
                    )
                    .await;
                }
                {
                    let mut rt = rnr.inner.lock();
                    rt.session_id = rt.session_id.wrapping_add(1);
                    if let Some(h) = rt.active_task_handle.take() {
                        h.abort();
                    }
                    rt.active_table_item_slot = None;
                    rt.client = None;
                }
                safe_force_stop_pathfinding(&client);
                sleep(Duration::from_millis(40)).await;
                exit_client(&client);
                if let Some(tx) = stop_tx_opt {
                    sleep(Duration::from_millis(400)).await;
                    let _ = tx.send(());
                }
            });
            self.emit_state();
            return Ok(());
        }

        self.log_acc(acc_id, &username, "warn", "Đang dừng bot...");
        if let Some(client) = client_opt {
            safe_force_stop_pathfinding(&client);
            std::thread::sleep(Duration::from_millis(40));
            exit_client(&client);
            if let Some(tx) = stop_tx_opt {
                // Hard-stop fallback if AppExit hasn't unwound within 400ms
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(400));
                    let _ = tx.send(());
                });
            }
        } else {
            if let Some(tx) = stop_tx_opt {
                let _ = tx.send(());
            }
            let mut rt = runner.inner.lock();
            rt.running = false;
            rt.phase = "stopped".to_string();
        }
        self.emit_state();
        Ok(())
    }

    pub fn start_many(self: &Arc<Self>, ids: Vec<String>) -> usize {
        let target_ids: Vec<String> = if ids.is_empty() {
            self.store
                .lock()
                .accounts
                .iter()
                .map(|a| a.id.clone())
                .collect()
        } else {
            ids
        };

        let stagger_ms = self.get_settings().start_stagger_ms;
        let count = target_ids.len();
        let mgr = Arc::clone(self);

        tokio::spawn(async move {
            for (idx, id) in target_ids.into_iter().enumerate() {
                if idx > 0 && stagger_ms > 0 {
                    sleep(Duration::from_millis(stagger_ms)).await;
                }
                if let Err(err) = mgr.start_account(&id) {
                    // Ignore "already running" silently in bulk start
                    if !err.contains("đang chạy") {
                        mgr.log_global("warn", format!("Bỏ qua {id}: {err}"));
                    }
                }
            }
        });

        count
    }

    pub fn stop_many(&self, ids: Vec<String>) -> usize {
        let target_ids: Vec<String> = if ids.is_empty() {
            self.store
                .lock()
                .accounts
                .iter()
                .map(|a| a.id.clone())
                .collect()
        } else {
            ids
        };
        let mut stopped = 0usize;
        for id in target_ids {
            if self.stop_account(&id).is_ok() {
                stopped += 1;
            }
        }
        stopped
    }

    // ------------------------------------------------------------------------
    // ACTIONS & CHAT (PER-ACCOUNT OR BROADCAST ALL ONLINE)
    // ------------------------------------------------------------------------

    fn active_client(&self, acc_id: &str) -> Result<(Client, Arc<AccountRunner>, u64, String), String> {
        let runner = self
            .runners
            .lock()
            .get(acc_id)
            .cloned()
            .ok_or_else(|| "Tài khoản chưa kết nối.".to_string())?;
        let username = self
            .get_account(acc_id)
            .map(|a| a.username)
            .unwrap_or_else(|| acc_id.to_string());
        let (client_opt, session_id) = {
            let rt = runner.inner.lock();
            (rt.client.clone(), rt.session_id)
        };
        let Some(client) = client_opt else {
            return Err(format!("{username} chưa kết nối."));
        };
        if !client.logged_in() {
            return Err(format!("{username} chưa vào trong world."));
        }
        Ok((client, Arc::clone(&runner), session_id, username))
    }

    pub fn send_chat(&self, target_acc_id: Option<String>, message: String) -> Result<usize, String> {
        let trimmed = message.trim();
        if trimmed.is_empty() {
            return Err("Tin nhắn trống.".to_string());
        }

        if let Some(id) = target_acc_id.filter(|s| !s.is_empty() && s != "all") {
            let (client, _, _, username) = self.active_client(&id)?;
            client.chat(trimmed.to_string());
            self.log_acc(&id, &username, "system", format!("[WEB] Đã gửi: {trimmed}"));
            return Ok(1);
        }

        let accounts = self.store.lock().accounts.clone();
        let mut sent = 0usize;
        for acc in accounts {
            if let Ok((client, _, _, username)) = self.active_client(&acc.id) {
                client.chat(trimmed.to_string());
                self.log_acc(
                    &acc.id,
                    &username,
                    "system",
                    format!("[WEB-ALL] Đã gửi: {trimmed}"),
                );
                sent += 1;
            }
        }
        if sent == 0 {
            return Err("Không có tài khoản nào đang online.".to_string());
        }
        Ok(sent)
    }

    pub fn trigger_action(self: &Arc<Self>, acc_id: &str, action: &str) -> Result<(), String> {
        let (client, runner, session_id, username) = self.active_client(acc_id)?;
        let manager = Arc::clone(self);
        let acc = self
            .get_account(acc_id)
            .ok_or_else(|| "Không tìm thấy tài khoản.".to_string())?;

        match action {
            "vao-dao" | "warp-selected" => {
                let was_server_ac = {
                    let rt = runner.inner.lock();
                    rt.autoclick_sent && !rt.autoclick_need_block
                };
                runner.cancel_active_task();
                {
                    let mut rt = runner.inner.lock();
                    rt.warp_selected = false;
                    rt.manual_idle = false;
                }
                let rnr = Arc::clone(&runner);
                runner.spawn_flow_task(async move {
                    stop_pathfinding_clean(&client).await;
                    if was_server_ac && rnr.is_session_valid(&client, session_id) {
                        stop_autoclick_for_nuker_return(&client, &manager, &rnr, session_id, Some(true)).await;
                    }
                    warp_to_selected_map_and_resume(
                        client,
                        manager,
                        rnr,
                        session_id,
                        "Người dùng bấm Warp map đang chọn",
                    )
                    .await;
                });
            }
            "goto-mine" => {
                runner.cancel_active_task();
                runner.inner.lock().manual_idle = false;
                let map_cfg = self.get_map_for_account(&acc);
                let rnr = Arc::clone(&runner);
                runner.spawn_flow_task(async move {
                    stop_pathfinding_clean(&client).await;
                    if is_at_hub(client.position()) {
                        warp_to_selected_map_and_resume(
                            client,
                            manager,
                            rnr,
                            session_id,
                            "Bot đang ở Hub — tự động vào cụm và Warp map đang chọn",
                        )
                        .await;
                        return;
                    }
                    if map_cfg.mode == "lobby" {
                        let _ = return_to_sanh_via_spawn(
                            &client,
                            &manager,
                            &rnr,
                            session_id,
                            &acc.id,
                            &username,
                            "Sảnh",
                        )
                        .await;
                        rnr.set_phase("online");
                        manager.emit_state();
                    } else if map_cfg.mode == "afk" {
                        di_vao_khu_afk(&client, &manager, &rnr, session_id, &map_cfg).await;
                    } else {
                        let arrived = di_den_vi_tri_dao(&client, &manager, &rnr, session_id).await;
                        if arrived && rnr.is_session_valid(&client, session_id) {
                            execute_map_operation(client, manager, rnr, session_id, &acc, &map_cfg).await;
                        }
                    }
                });
            }
            "autoclick" => {
                runner.halt_all_movement_and_loops();
                runner.inner.lock().manual_idle = false;
                tokio::spawn(async move {
                    stop_pathfinding_clean(&client).await;
                    gui_autoclick_an_toan(&client, &manager, &runner, session_id).await;
                });
            }
            "swing" => {
                client
                    .ecs
                    .lock()
                    .trigger(SwingArmEvent { entity: client.entity });
                self.log_acc(&acc.id, &username, "system", "Đã vẫy tay (Anti-AFK).");
            }
            "stop-move" => {
                runner.cancel_active_task();
                {
                    let mut rt = runner.inner.lock();
                    rt.phase = "online".to_string();
                    rt.manual_idle = true;
                }
                self.emit_state();
                self.log_acc(&acc.id, &username, "warn", "Đã dừng di chuyển — bot đang đứng yên.");
            }
            _ => return Err(format!("Hành động không hợp lệ: {action}")),
        }
        Ok(())
    }

    pub fn get_account_inventory(&self, acc_id: &str) -> Result<AccountInventoryDto, String> {
        let (client, _, _, username) = self.active_client(acc_id)?;
        let inv = client
            .get_component::<Inventory>()
            .ok_or_else(|| format!("Không đọc được kho đồ của {username}"))?;

        let player = inv.inventory_menu.as_player();
        let armor: Vec<Option<InventoryItemDto>> = player
            .armor
            .iter()
            .enumerate()
            .map(|(i, s)| item_stack_to_dto(5 + i, s))
            .collect();
        let offhand = item_stack_to_dto(45, &player.offhand);

        let mut container_title = None;
        let mut container_slots = Vec::new();
        let mut main = Vec::with_capacity(27);
        let mut hotbar = Vec::with_capacity(9);

        if let Some(cmenu) = &inv.container_menu {
            container_title = inv
                .container_menu_title
                .as_ref()
                .map(|t| t.to_string())
                .or_else(|| Some("Container".to_string()));
            let all_slots = cmenu.slots();
            let player_start = all_slots.len().saturating_sub(36);
            for (i, s) in all_slots.iter().take(player_start).enumerate() {
                container_slots.push(item_stack_to_dto(i, s));
            }
            let p_slots = &all_slots[player_start..];
            for (i, s) in p_slots.iter().take(27).enumerate() {
                main.push(item_stack_to_dto(9 + i, s));
            }
            for (i, s) in p_slots.iter().skip(27).take(9).enumerate() {
                hotbar.push(item_stack_to_dto(36 + i, s));
            }
        } else {
            for (i, s) in player.inventory.iter().take(27).enumerate() {
                main.push(item_stack_to_dto(9 + i, s));
            }
            for (i, s) in player.inventory.iter().skip(27).take(9).enumerate() {
                hotbar.push(item_stack_to_dto(36 + i, s));
            }
        }

        Ok(AccountInventoryDto {
            account_id: acc_id.to_string(),
            username,
            selected_hotbar_slot: inv.selected_hotbar_slot,
            armor,
            offhand,
            main,
            hotbar,
            container_title,
            container_slots,
        })
    }

    pub async fn open_account_pv(
        &self,
        acc_id: &str,
        pv: u8,
    ) -> Result<AccountInventoryDto, String> {
        let (client, runner, session_id, username) = self.active_client(acc_id)?;
        if pv == 0 {
            let h = client.get_inventory();
            if h.id() != 0 {
                h.close();
                sleep(Duration::from_millis(250)).await;
            }
            return self.get_account_inventory(acc_id);
        }

        if !(1..=4).contains(&pv) {
            return Err("PV chỉ hỗ trợ từ 1 đến 4.".to_string());
        }

        let h = client.get_inventory();
        if h.id() != 0 {
            h.close();
            sleep(Duration::from_millis(300)).await;
        }

        if !runner.is_session_valid(&client, session_id) {
            return Err(format!("{username} đã ngắt kết nối."));
        }

        client
            .ecs
            .lock()
            .entity_mut(client.entity)
            .insert(WaitingForInventoryOpen);
        client.chat(format!("/pv {pv}"));
        self.log_acc(acc_id, &username, "system", format!("Đang mở /pv {pv}..."));

        let deadline = Instant::now() + Duration::from_secs(4);
        let mut opened = false;
        while Instant::now() < deadline {
            sleep(Duration::from_millis(120)).await;
            if !runner.is_session_valid(&client, session_id) {
                return Err(format!("{username} đã ngắt kết nối."));
            }
            let still_waiting = client
                .ecs
                .lock()
                .get::<WaitingForInventoryOpen>(client.entity)
                .is_some();
            let has_container = client
                .get_component::<Inventory>()
                .map(|inv| inv.id != 0 && inv.container_menu.is_some())
                .unwrap_or(false);
            if !still_waiting && has_container {
                opened = true;
                break;
            }
        }

        if !opened {
            return Err(format!(
                "Không mở được /pv {pv} cho {username} (hết thời gian hoặc chưa có quyền)."
            ));
        }

        sleep(Duration::from_millis(200)).await;
        self.get_account_inventory(acc_id)
    }

    pub async fn scan_account_stats_gui(
        &self,
        acc_id: &str,
    ) -> Result<StatsGuiSnapshotDto, String> {
        let (client, runner, session_id, username) = self.active_client(acc_id)?;

        let prev_waiting_warp = {
            let mut rt = runner.inner.lock();
            let w = rt.waiting_for_warp_menu;
            rt.waiting_for_warp_menu = false;
            w
        };

        let restore_warp = |rnr: &Arc<AccountRunner>, sid: u64, prev: bool| {
            let mut rt = rnr.inner.lock();
            if rt.session_id == sid {
                rt.waiting_for_warp_menu = prev;
            }
        };

        let h = client.get_inventory();
        if h.id() != 0 {
            h.close();
            sleep(Duration::from_millis(250)).await;
        }

        if !runner.is_session_valid(&client, session_id) {
            restore_warp(&runner, session_id, prev_waiting_warp);
            return Err(format!("{username} đã ngắt kết nối."));
        }

        client
            .ecs
            .lock()
            .entity_mut(client.entity)
            .insert(WaitingForInventoryOpen);
        client.chat("/stats".to_string());
        self.log_acc(acc_id, &username, "system", "Đang mở /stats để quét bảng 9×6...");

        let deadline = Instant::now() + Duration::from_secs(4);
        let mut opened = false;
        while Instant::now() < deadline {
            sleep(Duration::from_millis(120)).await;
            if !runner.is_session_valid(&client, session_id) {
                restore_warp(&runner, session_id, prev_waiting_warp);
                return Err(format!("{username} đã ngắt kết nối."));
            }
            let still_waiting = client
                .ecs
                .lock()
                .get::<WaitingForInventoryOpen>(client.entity)
                .is_some();
            let has_container = client
                .get_component::<Inventory>()
                .map(|inv| inv.id != 0 && inv.container_menu.is_some())
                .unwrap_or(false);
            if !still_waiting && has_container {
                opened = true;
                break;
            }
        }

        if !opened {
            restore_warp(&runner, session_id, prev_waiting_warp);
            return Err(format!(
                "Không mở được bảng /stats cho {username} (hết thời gian chờ)."
            ));
        }

        sleep(Duration::from_millis(350)).await;

        let (title, mut slots, money_fallback) = {
            let inv = client
                .get_component::<Inventory>()
                .ok_or_else(|| format!("Không đọc được bảng /stats của {username}"))?;
            let Some(cmenu) = &inv.container_menu else {
                restore_warp(&runner, session_id, prev_waiting_warp);
                return Err(format!("Bảng /stats của {username} đã đóng."));
            };
            let title = inv
                .container_menu_title
                .as_ref()
                .map(|t| t.to_string())
                .unwrap_or_else(|| "Stats".to_string());
            let all_slots = cmenu.slots();
            let player_start = all_slots.len().saturating_sub(36);
            let mut out = Vec::with_capacity(54);
            let mut found_money = None;
            for (i, s) in all_slots.iter().take(player_start).enumerate() {
                if found_money.is_none() && !s.is_empty() {
                    let lines = collect_stack_text_lines(s);
                    found_money = extract_money_from_lines(&lines);
                }
                out.push(item_stack_to_dto(i, s));
            }
            (title, out, found_money)
        };

        // Ensure a consistent 9x6 (54-slot) frame
        while slots.len() < 54 {
            slots.push(None);
        }

        let h = client.get_inventory();
        if h.id() != 0 {
            h.close();
        }

        let filled_count = slots.iter().filter(|s| s.is_some()).count();
        let snap = StatsGuiSnapshotDto {
            account_id: acc_id.to_string(),
            username: username.clone(),
            title,
            scanned_at: Local::now().format("%H:%M:%S").to_string(),
            slots,
        };

        {
            let mut rt = runner.inner.lock();
            if rt.session_id == session_id {
                if rt.money.is_none() && money_fallback.is_some() {
                    rt.money = money_fallback;
                }
                rt.stats_gui = Some(snap.clone());
                rt.waiting_for_warp_menu = prev_waiting_warp;
            }
        }
        self.emit_state();
        self.log_acc(
            acc_id,
            &username,
            "success",
            format!("Đã quét bảng /stats ({filled_count} ô vật phẩm)."),
        );

        Ok(snap)
    }

    fn snapshot_current_container(
        client: &Client,
        acc_id: &str,
        username: &str,
        fallback_title: &str,
    ) -> Result<StatsGuiSnapshotDto, String> {
        let inv = client
            .get_component::<Inventory>()
            .ok_or_else(|| format!("Không đọc được bảng {fallback_title} của {username}"))?;
        let Some(cmenu) = &inv.container_menu else {
            return Err(format!("Bảng {fallback_title} của {username} chưa mở hoặc đã đóng."));
        };
        let title = inv
            .container_menu_title
            .as_ref()
            .map(|t| t.to_string())
            .unwrap_or_else(|| fallback_title.to_string());
        let all_slots = cmenu.slots();
        let player_start = all_slots.len().saturating_sub(36);
        let mut slots = Vec::with_capacity(player_start.max(27));
        for (i, s) in all_slots.iter().take(player_start).enumerate() {
            slots.push(item_stack_to_dto(i, s));
        }
        let target_len = if slots.is_empty() {
            27
        } else {
            slots.len().div_ceil(9) * 9
        };
        while slots.len() < target_len {
            slots.push(None);
        }
        Ok(StatsGuiSnapshotDto {
            account_id: acc_id.to_string(),
            username: username.to_string(),
            title,
            scanned_at: Local::now().format("%H:%M:%S").to_string(),
            slots,
        })
    }

    pub async fn open_account_mastery(
        &self,
        acc_id: &str,
    ) -> Result<StatsGuiSnapshotDto, String> {
        let (client, runner, session_id, username) = self.active_client(acc_id)?;

        let prev_waiting_warp = {
            let mut rt = runner.inner.lock();
            let w = rt.waiting_for_warp_menu;
            rt.waiting_for_warp_menu = false;
            w
        };

        let restore_warp = |rnr: &Arc<AccountRunner>, sid: u64, prev: bool| {
            let mut rt = rnr.inner.lock();
            if rt.session_id == sid {
                rt.waiting_for_warp_menu = prev;
            }
        };

        let h = client.get_inventory();
        if h.id() != 0 {
            h.close();
            sleep(Duration::from_millis(250)).await;
        }

        if !runner.is_session_valid(&client, session_id) {
            restore_warp(&runner, session_id, prev_waiting_warp);
            return Err(format!("{username} đã ngắt kết nối."));
        }

        client
            .ecs
            .lock()
            .entity_mut(client.entity)
            .insert(WaitingForInventoryOpen);
        client.chat("/mastery".to_string());
        self.log_acc(acc_id, &username, "system", "Đang mở /mastery để quét bảng...");

        let deadline = Instant::now() + Duration::from_secs(4);
        let mut opened = false;
        while Instant::now() < deadline {
            sleep(Duration::from_millis(120)).await;
            if !runner.is_session_valid(&client, session_id) {
                restore_warp(&runner, session_id, prev_waiting_warp);
                return Err(format!("{username} đã ngắt kết nối."));
            }
            let still_waiting = client
                .ecs
                .lock()
                .get::<WaitingForInventoryOpen>(client.entity)
                .is_some();
            let has_container = client
                .get_component::<Inventory>()
                .map(|inv| inv.id != 0 && inv.container_menu.is_some())
                .unwrap_or(false);
            if !still_waiting && has_container {
                opened = true;
                break;
            }
        }

        restore_warp(&runner, session_id, prev_waiting_warp);

        if !opened {
            return Err(format!(
                "Không mở được bảng /mastery cho {username} (hết thời gian chờ)."
            ));
        }

        sleep(Duration::from_millis(350)).await;

        let snap = Self::snapshot_current_container(&client, acc_id, &username, "Mastery")?;
        let filled = snap.slots.iter().filter(|s| s.is_some()).count();
        {
            let mut rt = runner.inner.lock();
            if rt.session_id == session_id {
                rt.mastery_gui = Some(snap.clone());
            }
        }
        self.log_acc(
            acc_id,
            &username,
            "success",
            format!("Đã mở & quét bảng /mastery ({filled} ô vật phẩm)."),
        );
        Ok(snap)
    }

    pub async fn click_account_mastery_slot(
        &self,
        acc_id: &str,
        slot: usize,
        right_click: bool,
    ) -> Result<StatsGuiSnapshotDto, String> {
        let (client, runner, session_id, username) = self.active_client(acc_id)?;

        // Re-open /mastery automatically if container was closed
        let is_open = client
            .get_component::<Inventory>()
            .map(|inv| inv.id != 0 && inv.container_menu.is_some())
            .unwrap_or(false);
        if !is_open {
            let _ = self.open_account_mastery(acc_id).await?;
        }

        let max_slots = client
            .get_component::<Inventory>()
            .and_then(|inv| {
                inv.container_menu
                    .as_ref()
                    .map(|m| m.slots().len().saturating_sub(36))
            })
            .unwrap_or(0);
        if slot >= max_slots {
            return Err(format!("Ô Mastery #{slot} không hợp lệ (tối đa {max_slots} ô)."));
        }

        let h = client.get_inventory();
        if h.id() != 0 {
            if right_click {
                h.right_click(slot);
            } else {
                h.left_click(slot);
            }
        } else {
            return Err(format!("Bảng /mastery của {username} đã đóng."));
        }

        self.log_acc(
            acc_id,
            &username,
            "system",
            format!(
                "Mastery: {} ô #{} ({})",
                if right_click { "chuột phải" } else { "chuột trái" },
                slot + 1,
                if right_click { "+5 điểm" } else { "+1 điểm" }
            ),
        );

        sleep(Duration::from_millis(280)).await;

        if !runner.is_session_valid(&client, session_id) {
            return Err(format!("{username} đã ngắt kết nối."));
        }

        let still_open = client
            .get_component::<Inventory>()
            .map(|inv| inv.id != 0 && inv.container_menu.is_some())
            .unwrap_or(false);
        let snap = if still_open {
            Self::snapshot_current_container(&client, acc_id, &username, "Mastery")?
        } else {
            self.open_account_mastery(acc_id).await?
        };

        {
            let mut rt = runner.inner.lock();
            if rt.session_id == session_id {
                rt.mastery_gui = Some(snap.clone());
            }
        }
        Ok(snap)
    }

    pub fn close_account_container(&self, acc_id: &str) {
        if let Ok((client, _, _, _)) = self.active_client(acc_id) {
            let h = client.get_inventory();
            if h.id() != 0 {
                h.close();
            }
        }
    }

    pub fn read_account_mastery_live(
        &self,
        acc_id: &str,
    ) -> Result<StatsGuiSnapshotDto, String> {
        let (client, runner, session_id, username) = self.active_client(acc_id)?;
        let has_open = client
            .get_component::<Inventory>()
            .map(|inv| inv.id != 0 && inv.container_menu.is_some())
            .unwrap_or(false);
        if has_open {
            let snap = Self::snapshot_current_container(&client, acc_id, &username, "Mastery")?;
            let mut rt = runner.inner.lock();
            if rt.session_id == session_id {
                rt.mastery_gui = Some(snap.clone());
            }
            return Ok(snap);
        }
        if let Some(cached) = runner.inner.lock().mastery_gui.clone() {
            return Ok(cached);
        }
        Err(format!("Bảng /mastery của {username} chưa mở."))
    }

    pub fn get_account_gui_cache(
        &self,
        acc_id: &str,
    ) -> (Option<StatsGuiSnapshotDto>, Option<StatsGuiSnapshotDto>) {
        let runners = self.runners.lock();
        if let Some(r) = runners.get(acc_id) {
            let rt = r.inner.lock();
            return (rt.stats_gui.clone(), rt.mastery_gui.clone());
        }
        (None, None)
    }

    pub async fn drop_account_slot(
        &self,
        req: DropSlotReq,
    ) -> Result<AccountInventoryDto, String> {
        let (client, runner, session_id, username) = self.active_client(&req.id)?;
        let src = req.source.trim().to_lowercase();

        if src == "inventory" {
            if !(9..=35).contains(&req.slot) {
                return Err("Chỉ cho phép vứt ô trong Kho đồ chính (9–35), không vứt Hotbar hoặc trang bị.".to_string());
            }
            let h = client.get_inventory();
            if h.id() != 0 {
                h.close();
                sleep(Duration::from_millis(250)).await;
            }
            let stack = client
                .get_component::<Inventory>()
                .and_then(|inv| inv.inventory_menu.as_player().inventory.get(req.slot - 9).cloned())
                .unwrap_or_default();
            if stack.is_empty() {
                return Err(format!("Ô #{} đang trống.", req.slot));
            }
            if is_tool_or_equipment(&stack) {
                return Err("Công cụ / trang bị được bảo vệ, không cho phép vứt.".to_string());
            }
            if let Some(handle) = client.open_inventory() {
                let slot = req.slot as u16;
                if req.single {
                    handle.click(ThrowClick::Single { slot });
                } else {
                    handle.click(ThrowClick::All { slot });
                }
                sleep(Duration::from_millis(200)).await;
                handle.close();
            }
            sleep(Duration::from_millis(200)).await;
            self.log_acc(
                &req.id,
                &username,
                "system",
                format!("Đã vứt {} tại Kho đồ ô #{}.", if req.single { "1 cái" } else { "1 ô" }, req.slot),
            );
            return self.get_account_inventory(&req.id);
        }

        // Dropping from currently open container or specific PV 1..=4
        if let Some(pv_str) = src.strip_prefix("pv")
            && let Ok(pv_num) = pv_str.parse::<u8>()
            && (1..=4).contains(&pv_num)
        {
            let has_open = client
                .get_component::<Inventory>()
                .map(|inv| inv.id != 0 && inv.container_menu.is_some())
                .unwrap_or(false);
            if !has_open {
                let _ = self.open_account_pv(&req.id, pv_num).await?;
            }
        }

        if !runner.is_session_valid(&client, session_id) {
            return Err(format!("{username} đã ngắt kết nối."));
        }

        let handle = client.get_inventory();
        if handle.id() == 0 {
            return Err("Chưa có PV nào đang mở để vứt ô này.".to_string());
        }
        let contents = handle.contents().unwrap_or_default();
        let Some(stack) = contents.get(req.slot) else {
            return Err(format!("Ô PV #{} không hợp lệ.", req.slot));
        };
        if stack.is_empty() {
            return Err(format!("Ô PV #{} đang trống.", req.slot));
        }
        if is_tool_or_equipment(stack) {
            return Err("Công cụ / trang bị được bảo vệ, không cho phép vứt.".to_string());
        }

        let slot = req.slot as u16;
        if req.single {
            handle.click(ThrowClick::Single { slot });
        } else {
            handle.click(ThrowClick::All { slot });
        }
        sleep(Duration::from_millis(250)).await;
        self.log_acc(
            &req.id,
            &username,
            "system",
            format!("Đã vứt {} tại {} ô #{}.", if req.single { "1 cái" } else { "1 ô" }, src.to_uppercase(), req.slot),
        );
        self.get_account_inventory(&req.id)
    }

    pub fn start_collect(self: &Arc<Self>, req: CollectRequest) -> Result<usize, String> {
        let has_selected_slots = !req.selected_slots.is_empty();
        if !req.drop_inventory && req.pvs.is_empty() && !has_selected_slots {
            return Err("Hãy bật ít nhất Kho đồ, một PV (1–4), hoặc chọn ô cần vứt.".to_string());
        }
        if req.filter_mode == "selected" && req.selected_items.is_empty() && !has_selected_slots {
            return Err("Hãy chọn ít nhất 1 ô hoặc vật phẩm cần vứt (hoặc chuyển sang vứt tất cả).".to_string());
        }

        let target_ids: Vec<String> = if req.account_ids.is_empty() {
            self.store.lock().accounts.iter().map(|a| a.id.clone()).collect()
        } else {
            req.account_ids.clone()
        };

        let mut launched = Vec::new();
        for id in target_ids {
            if let Ok((client, runner, session_id, username)) = self.active_client(&id) {
                launched.push((id, client, runner, session_id, username));
            }
        }

        if launched.is_empty() {
            return Err("Không có tài khoản nào đang online để gom đồ.".to_string());
        }

        let count = launched.len();
        self.log_global(
            "system",
            format!(
                "Bắt đầu gom đồ cho {count} tài khoản tới ({:.2}, {:.2}, {:.2}) hướng {:.1}/{:.1}.",
                req.position.x, req.position.y, req.position.z, req.yaw, req.pitch
            ),
        );
        let mgr = Arc::clone(self);
        let stagger = req.stagger_ms;
        for (idx, (_, client, runner, session_id, _)) in launched.into_iter().enumerate() {
            runner.task_cancelled.store(false, Ordering::SeqCst);
            {
                let mut rt = runner.inner.lock();
                if rt.session_id == session_id {
                    rt.phase = "collecting".to_string();
                }
            }
            let mgr_c = Arc::clone(&mgr);
            let rnr_c = Arc::clone(&runner);
            let req_c = req.clone();
            let delay_ms = stagger.saturating_mul(idx as u64);
            runner.spawn_flow_task(async move {
                if delay_ms > 0 {
                    let deadline = Instant::now() + Duration::from_millis(delay_ms);
                    while Instant::now() < deadline {
                        if !rnr_c.is_session_valid(&client, session_id)
                            || rnr_c.is_task_cancelled()
                        {
                            return;
                        }
                        sleep(Duration::from_millis(80)).await;
                    }
                }
                gom_do_account(client, mgr_c, rnr_c, session_id, req_c).await;
            });
        }
        self.emit_state();

        Ok(count)
    }

    pub fn stop_collect(self: &Arc<Self>, ids: Vec<String>) -> Result<usize, String> {
        let target_ids: Vec<String> = if ids.is_empty() {
            self.store.lock().accounts.iter().map(|a| a.id.clone()).collect()
        } else {
            ids
        };

        let mut stopped = 0usize;
        for id in target_ids {
            let Some(runner) = self.runners.lock().get(&id).cloned() else {
                continue;
            };
            let (is_collecting, client_opt, session_id) = {
                let rt = runner.inner.lock();
                (
                    rt.phase == "collecting",
                    rt.client.clone(),
                    rt.session_id,
                )
            };
            if !is_collecting {
                continue;
            }
            stopped += 1;
            runner.task_cancelled.store(true, Ordering::SeqCst);
            runner.cancel_nav();
            runner.abort_flow_task();
            {
                let mut rt = runner.inner.lock();
                if rt.session_id == session_id {
                    rt.dang_thuc_thi_vao_dao = false;
                    rt.phase = "online".to_string();
                }
            }
            if let Some(client) = client_opt
                && client.logged_in()
            {
                safe_force_stop_pathfinding(&client);
                client.walk(WalkDirection::None);
                disable_sprint(&client);
                let h = client.get_inventory();
                if h.id() != 0 {
                    h.close();
                }
                if let Some(acc) = self.get_account(&id) {
                    self.log_acc(
                        &id,
                        &acc.username,
                        "warn",
                        "⏹ Đã TẮT Gom đồ — tự động đưa bot quay lại vị trí cũ...",
                    );
                }
                let mgr = Arc::clone(self);
                let rnr = Arc::clone(&runner);
                runner.spawn_flow_task(async move {
                    rnr.task_cancelled.store(false, Ordering::SeqCst);
                    return_bot_after_collect(client, mgr, rnr, session_id, None, None).await;
                });
            }
        }
        self.emit_state();
        Ok(stopped)
    }

    pub async fn scan_collect_items(&self, req: ScanCollectReq) -> Result<Vec<ScannedItemDto>, String> {
        let target_ids: Vec<String> = if req.account_ids.is_empty() {
            self.store.lock().accounts.iter().map(|a| a.id.clone()).collect()
        } else {
            req.account_ids.clone()
        };

        let mut active = Vec::new();
        for id in target_ids {
            if let Ok((client, runner, session_id, username)) = self.active_client(&id) {
                active.push((client, runner, session_id, username));
            }
        }

        if active.is_empty() {
            return Err("Không có tài khoản nào đang online để quét đồ.".to_string());
        }

        // Map (item_id_lc, custom_name_lc) -> (item_id, custom_name, total_count, stacks, sources)
        let mut agg: HashMap<(String, String), (String, Option<String>, i64, usize, HashSet<String>)> =
            HashMap::new();

        let mut record_stack = |stack: &ItemStack, source: &str| {
            if stack.is_empty() || is_tool_or_equipment(stack) {
                return;
            }
            if let Some((item_id, custom_name)) = stack_item_identity(stack) {
                let key = (
                    item_id.to_lowercase(),
                    custom_name.as_deref().unwrap_or("").to_lowercase(),
                );
                let entry = agg.entry(key).or_insert_with(|| {
                    (item_id, custom_name, 0, 0, HashSet::new())
                });
                entry.2 += stack.count() as i64;
                entry.3 += 1;
                entry.4.insert(source.to_string());
            }
        };

        for (client, _, _, _) in &active {
            if let Some(inv) = client.get_component::<Inventory>() {
                let player = inv.inventory_menu.as_player();
                for stack in player.inventory.iter().take(27) {
                    record_stack(stack, "Kho đồ");
                }
            }
        }

        let valid_pvs: Vec<u8> = req
            .scan_pvs
            .into_iter()
            .filter(|&p| (1..=4).contains(&p))
            .collect();

        if !valid_pvs.is_empty() {
            // Scan PVs across selected online accounts (capped at 6 bots per scan to avoid server flood)
            for (client, runner, session_id, username) in active.iter().take(6) {
                for &pv_num in &valid_pvs {
                    if !runner.is_session_valid(client, *session_id) {
                        break;
                    }
                    let h = client.get_inventory();
                    if h.id() != 0 {
                        h.close();
                        sleep(Duration::from_millis(300)).await;
                    }
                    client
                        .ecs
                        .lock()
                        .entity_mut(client.entity)
                        .insert(WaitingForInventoryOpen);
                    client.chat(format!("/pv {pv_num}"));
                    if let Some(handle) = client.wait_for_container_open(Some(70)).await {
                        sleep(Duration::from_millis(350)).await;
                        if let Some(contents) = handle.contents() {
                            let src = format!("PV {pv_num}");
                            for stack in &contents {
                                record_stack(stack, &src);
                            }
                        }
                        handle.close();
                        sleep(Duration::from_millis(500)).await;
                    } else {
                        self.log_acc(
                            &runner.account_id,
                            username,
                            "warn",
                            format!("Không mở được /pv {pv_num} khi quét vật phẩm."),
                        );
                    }
                }
            }
        }

        let mut list: Vec<ScannedItemDto> = agg
            .into_values()
            .map(|(item_id, custom_name, total_count, stacks, sources)| {
                let mut src_vec: Vec<String> = sources.into_iter().collect();
                src_vec.sort();
                ScannedItemDto {
                    item_id,
                    custom_name,
                    total_count,
                    stacks,
                    sources: src_vec,
                }
            })
            .collect();
        list.sort_by(|a, b| {
            b.total_count
                .cmp(&a.total_count)
                .then_with(|| a.item_id.cmp(&b.item_id))
        });
        Ok(list)
    }

    pub fn check_ping(&self) -> Result<usize, String> {
        let snap = self.state_snapshot();
        if snap.statuses.is_empty() {
            return Err("Chưa có tài khoản nào để check Ping!".to_string());
        }
        let mut online = 0usize;
        for st in &snap.statuses {
            if st.connected {
                online += 1;
                let ping_str = st
                    .ping_ms
                    .map(|p| format!("{p}ms"))
                    .unwrap_or_else(|| "N/A".to_string());
                self.log_acc(&st.id, &st.username, "system", format!("Ping: {ping_str}"));
            }
        }
        if online == 0 {
            return Err("Chưa có tài khoản nào đang online để đo Ping!".to_string());
        }
        self.emit_state();
        Ok(online)
    }

    pub fn refresh_account_stats(self: &Arc<Self>, ids: Vec<String>) -> Result<usize, String> {
        let target_ids: Vec<String> = if ids.is_empty() {
            self.store
                .lock()
                .accounts
                .iter()
                .map(|a| a.id.clone())
                .collect()
        } else {
            ids
        };

        let mut launched = 0usize;
        for acc_id in target_ids {
            if let Ok((client, runner, session_id, _)) = self.active_client(&acc_id) {
                let delay_ms = (launched as u64) * 650;
                launched += 1;
                let mgr = Arc::clone(self);
                let rnr = Arc::clone(&runner);
                tokio::spawn(async move {
                    if delay_ms > 0 {
                        sleep(Duration::from_millis(delay_ms)).await;
                    }
                    if rnr.is_session_valid(&client, session_id) {
                        scan_account_stats_and_prestige(&client, &mgr, &rnr, session_id).await;
                    }
                });
            }
        }

        if launched == 0 {
            return Err("Chưa có tài khoản nào đang online để quét Tiền / Prestige / Ascension!".to_string());
        }
        Ok(launched)
    }
}

fn parse_socks5_proxy(raw: &str) -> Result<Proxy, String> {
    let cleaned = raw
        .trim()
        .trim_start_matches("socks5://")
        .trim_start_matches("socks5h://");

    // Support user:pass@host:port OR host:port OR host:port:user:pass
    let (host_port, auth) = if let Some((cred, hp)) = cleaned.split_once('@') {
        let (u, p) = cred
            .split_once(':')
            .ok_or_else(|| "Định dạng auth phải là user:pass@ip:port".to_string())?;
        (hp.to_string(), Some(UserKey::new(u, p)))
    } else {
        let parts: Vec<&str> = cleaned.split(':').collect();
        match parts.len() {
            2 => (format!("{}:{}", parts[0], parts[1]), None),
            4 => (
                format!("{}:{}", parts[0], parts[1]),
                Some(UserKey::new(parts[2], parts[3])),
            ),
            _ => {
                return Err(
                    "Proxy phải có dạng ip:port hoặc ip:port:user:pass hoặc user:pass@ip:port"
                        .to_string(),
                );
            }
        }
    };

    let addr = host_port
        .to_socket_addrs()
        .map_err(|e| format!("Không phân giải được địa chỉ proxy: {e}"))?
        .next()
        .ok_or_else(|| "Không tìm thấy IP cho proxy".to_string())?;

    Ok(Proxy::new(addr, auth))
}

// ============================================================================
// AZALEA STATE & PER-ACCOUNT BOT LOGIC
// ============================================================================

#[derive(Clone, Component)]
struct AzaleaState {
    manager: Arc<BotManager>,
    runner: Arc<AccountRunner>,
}

impl Default for AzaleaState {
    fn default() -> Self {
        Self {
            manager: BotManager::new_in_memory(),
            runner: AccountRunner::new("default".to_string()),
        }
    }
}

fn block_duoi_chan(bot: &Client) -> Option<BlockPos> {
    let pos = bot.position();
    let bx = pos.x.floor() as i32;
    let stand_y = (pos.y - 0.05).floor() as i32;
    let bz = pos.z.floor() as i32;
    let world = bot.world();
    let guard = world.read();
    for dy in 0..=1 {
        let block_pos = BlockPos::new(bx, stand_y - dy, bz);
        if let Some(state) = guard.get_block_state(block_pos)
            && state != azalea::block::BlockState::AIR
            && !state.is_air()
        {
            return Some(block_pos);
        }
    }
    None
}

fn enable_sprint(bot: &Client) {
    bot.sprint(SprintDirection::Forward);
}

fn disable_sprint(bot: &Client) {
    bot.walk(WalkDirection::None);
}

fn is_chunk_loaded_at(bot: &Client, bp: BlockPos) -> bool {
    let world = bot.world();
    let loaded = world.read().get_block_state(bp).is_some();
    loaded
}

fn is_block_standable_in_world(world: &azalea::world::Instance, bp: BlockPos) -> Option<bool> {
    let feet = world.get_block_state(bp)?;
    let head = world.get_block_state(bp.up(1))?;
    let below = world.get_block_state(bp.down(1))?;
    let standable = azalea::pathfinder::world::is_block_state_passable(feet)
        && azalea::pathfinder::world::is_block_state_passable(head)
        && (azalea::pathfinder::world::is_block_state_standable(below)
            || azalea::pathfinder::world::is_block_state_carpet(feet));
    Some(standable)
}

/// Searches for a standable Y near `ref_y` in loaded chunk at `(x, z)` (used by `align_exact_xz`).
fn find_walkable_y_near(
    world: &azalea::world::Instance,
    x: i32,
    ref_y: i32,
    z: i32,
    min_dy: i32,
    max_dy: i32,
) -> Option<Option<i32>> {
    world.get_block_state(BlockPos::new(x, ref_y, z))?;
    let max_span = max_dy.abs().max(min_dy.abs());
    for d in 0..=max_span {
        if d == 0 {
            if 0 >= min_dy
                && 0 <= max_dy
                && is_block_standable_in_world(world, BlockPos::new(x, ref_y, z)) == Some(true)
            {
                return Some(Some(ref_y));
            }
        } else {
            let up_dy = d;
            if up_dy >= min_dy
                && up_dy <= max_dy
                && is_block_standable_in_world(world, BlockPos::new(x, ref_y + up_dy, z))
                    == Some(true)
            {
                return Some(Some(ref_y + up_dy));
            }
            let dn_dy = -d;
            if dn_dy >= min_dy
                && dn_dy <= max_dy
                && is_block_standable_in_world(world, BlockPos::new(x, ref_y + dn_dy, z))
                    == Some(true)
            {
                return Some(Some(ref_y + dn_dy));
            }
        }
    }
    Some(None)
}

fn coord_dist_3d(a: Coord, b: Coord) -> f64 {
    ((a.x - b.x).powi(2) + (a.y - b.y).powi(2) + (a.z - b.z).powi(2)).sqrt()
}

fn describe_nav_surroundings(bot: &Client, pos: Vec3, target_block: BlockPos) -> String {
    let bx = pos.x.floor() as i32;
    let by = pos.y.floor() as i32;
    let bz = pos.z.floor() as i32;
    let dx = (target_block.x - bx).signum();
    let dz = (target_block.z - bz).signum();
    let world = bot.world();
    let guard = world.read();
    let fmt_bp = |bp: BlockPos| -> String {
        match guard.get_block_state(bp) {
            Some(st) => format!("{:?}", BlockKind::from(st)),
            None => "Unloaded".to_string(),
        }
    };
    let feet = fmt_bp(BlockPos::new(bx, by, bz));
    let below = fmt_bp(BlockPos::new(bx, by - 1, bz));
    let ahead0 = fmt_bp(BlockPos::new(bx + dx, by, bz + dz));
    let ahead1 = fmt_bp(BlockPos::new(bx + dx, by + 1, bz + dz));
    let target_loaded = guard.get_block_state(target_block).is_some();
    format!(
        "feet={feet}, below={below}, ahead=[{ahead0}/{ahead1}], target_chunk_loaded={target_loaded}"
    )
}

enum GotoLegOutcome {
    Finished,
    Stalled,
    Cancelled,
}

/// Pure standard Azalea pathfinder runner:
/// - Delegates 100% of movement, sprinting, jumping, parkour, water swimming, ladders,
///   obstruction patching, and long-distance partial-path chunk streaming (`recalculate_near_end_of_path`
///   + `queued_path`) directly to Azalea's native `PathfinderPlugin` (`bot.goto_with_opts`).
/// - NEVER forces manual `enable_sprint` before `goto_with_opts` (which would fight Azalea's `tick_execute_path`).
/// - Watches `runner.nav_cancel_notify` so stopping/cancelling drops `goto_fut` in < 1ms before ECS teardown.
/// - Passively records walked breadcrumbs & visited 8x8 cells every 750ms and logs progress every 12s.
#[allow(clippy::too_many_arguments)]
async fn goto_leg_with_progress<G: azalea::pathfinder::goals::Goal + 'static>(
    bot: &Client,
    manager: &Arc<BotManager>,
    acc_meta: Option<&AccountConfig>,
    runner: &AccountRunner,
    session_id: u64,
    nav_gen: u64,
    goal: G,
    opts: PathfinderOpts,
    stall_timeout: Duration,
    target_vec: Vec3,
    label: &str,
    trail: &mut Vec<Coord>,
    visited_cells: &mut std::collections::HashMap<(i32, i32), u32>,
) -> GotoLegOutcome {
    if !runner.is_nav_valid(bot, session_id, nav_gen) {
        return GotoLegOutcome::Cancelled;
    }

    let goto_fut = bot.goto_with_opts(goal, opts);
    tokio::pin!(goto_fut);

    let mut last_progress_pos = bot.position();
    let mut last_progress_at = Instant::now();
    let mut last_log_at = Instant::now();
    let mut last_cell = (
        (last_progress_pos.x.floor() as i32).div_euclid(8),
        (last_progress_pos.z.floor() as i32).div_euclid(8),
    );

    let record_sample = |cur: Vec3,
                         trail: &mut Vec<Coord>,
                         visited_cells: &mut std::collections::HashMap<(i32, i32), u32>,
                         last_cell: &mut (i32, i32)| {
        let c = Coord::new(cur.x, cur.y, cur.z);
        if trail
            .last()
            .is_none_or(|&prev| coord_dist_3d(prev, c) >= 4.5)
        {
            trail.push(c);
        }
        let cell = (
            (cur.x.floor() as i32).div_euclid(8),
            (cur.z.floor() as i32).div_euclid(8),
        );
        if cell != *last_cell {
            *last_cell = cell;
            *visited_cells.entry(cell).or_insert(0) += 1;
        }
    };

    loop {
        tokio::select! {
            _ = runner.nav_cancel_notify.notified() => {
                if !runner.is_nav_valid(bot, session_id, nav_gen) {
                    if !runner.is_shutting_down() {
                        stop_pathfinding_clean(bot).await;
                    }
                    return GotoLegOutcome::Cancelled;
                }
            }
            _ = &mut goto_fut => {
                if runner.is_nav_valid(bot, session_id, nav_gen) {
                    record_sample(bot.position(), trail, visited_cells, &mut last_cell);
                }
                return GotoLegOutcome::Finished;
            }
            _ = sleep(Duration::from_millis(750)) => {
                if !runner.is_nav_valid(bot, session_id, nav_gen) {
                    if !runner.is_shutting_down() {
                        stop_pathfinding_clean(bot).await;
                    }
                    return GotoLegOutcome::Cancelled;
                }
                let cur = bot.position();
                record_sample(cur, trail, visited_cells, &mut last_cell);
                if cur.distance_to(last_progress_pos) >= 0.75 {
                    last_progress_pos = cur;
                    last_progress_at = Instant::now();
                    let rem = cur.distance_to(target_vec);
                    if rem > 20.0
                        && last_log_at.elapsed() >= Duration::from_secs(12)
                        && let Some(acc) = acc_meta
                    {
                        last_log_at = Instant::now();
                        manager.log_acc(
                            &acc.id,
                            &acc.username,
                            "system",
                            format!("Azalea đang di chuyển tới {label}... còn cách {rem:.1}m"),
                        );
                    }
                } else if last_progress_at.elapsed() >= stall_timeout {
                    stop_pathfinding_clean(bot).await;
                    return GotoLegOutcome::Stalled;
                }
            }
        }
    }
}

/// Pure-Azalea final sub-block alignment:
/// Gently walks (no sprint) towards exact decimal `(target.x, target.z)` once Azalea's
/// block-level pathfinder has brought the bot onto/adjacent to the target block.
/// Stops cleanly within `<= 0.30m` or immediately if blocked/dropping off a ledge.
async fn align_exact_xz(
    bot: &Client,
    runner: &AccountRunner,
    session_id: u64,
    nav_gen: u64,
    target_vec: Vec3,
) {
    let start_pos = bot.position();
    let start_horiz =
        ((start_pos.x - target_vec.x).powi(2) + (start_pos.z - target_vec.z).powi(2)).sqrt();
    let start_dy = (start_pos.y - target_vec.y).abs();
    if start_horiz <= 0.25 || start_horiz > 2.6 || start_dy > 1.5 {
        return;
    }

    // Safety check: confirm the target column has a safe standable floor (or carpet)
    // within 2 blocks below current feet so we never walk off into an open pit/lava/void.
    let target_has_floor = {
        let world = bot.world();
        let guard = world.read();
        let tx = target_vec.x.floor() as i32;
        let tz = target_vec.z.floor() as i32;
        let fy = start_pos.y.floor() as i32;
        find_walkable_y_near(&guard, tx, fy, tz, -2, 1)
            .is_some_and(|y_opt| y_opt.is_some())
    };
    if !target_has_floor {
        return;
    }

    let mut best_horiz = start_horiz;
    let started_at = Instant::now();
    let mut last_progress_at = Instant::now();

    while started_at.elapsed() < Duration::from_millis(2600) {
        if !runner.is_nav_valid(bot, session_id, nav_gen) {
            break;
        }
        let cur = bot.position();
        let horiz = ((cur.x - target_vec.x).powi(2) + (cur.z - target_vec.z).powi(2)).sqrt();
        if horiz <= 0.25 {
            break;
        }
        if cur.y < start_pos.y - 0.8 || (cur.y - target_vec.y).abs() > 1.6 {
            break;
        }
        if horiz < best_horiz - 0.02 {
            best_horiz = horiz;
            last_progress_at = Instant::now();
        } else if horiz > best_horiz + 0.25
            || last_progress_at.elapsed() >= Duration::from_millis(550)
        {
            break;
        }

        bot.look_at(Vec3::new(target_vec.x, cur.y + 1.62, target_vec.z));
        bot.walk(WalkDirection::Forward);
        sleep(Duration::from_millis(45)).await;
    }

    bot.walk(WalkDirection::None);
    disable_sprint(bot);
}

fn is_reached_destination(pos: Vec3, target_vec: Vec3, arrival_radius: f64, tight_goal: bool) -> bool {
    let horiz = ((pos.x - target_vec.x).powi(2) + (pos.z - target_vec.z).powi(2)).sqrt();
    let dy = (pos.y - target_vec.y).abs();
    if tight_goal {
        horiz <= arrival_radius && dy <= 1.35
    } else {
        pos.distance_to(target_vec) <= arrival_radius || (horiz <= arrival_radius && dy <= 2.0)
    }
}

/// Exclusive Map 6 & Map 8 mine high-drop move executor (matches native Azalea `execute_descend_move`).
fn execute_high_drop_move(mut ctx: azalea::pathfinder::moves::ExecuteCtx) {
    let target = ctx.target;
    let start = ctx.start;
    let position = ctx.position;

    let start_center = start.center();
    let center = target.center();
    let horizontal_distance_from_target = (center - position).horizontal_distance_squared().sqrt();
    let horizontal_distance_from_start =
        (start_center - position).horizontal_distance_squared().sqrt();

    let dest_ahead = Vec3::new(
        start_center.x + (center.x - start_center.x) * 1.5,
        center.y,
        start_center.z + (center.z - start_center.z) * 1.5,
    );

    if BlockPos::from(position).horizontal_distance_squared_to(target) > 0
        || horizontal_distance_from_target > 0.25
    {
        if horizontal_distance_from_start < 1.25 {
            ctx.look_at(dest_ahead);
            ctx.walk(WalkDirection::Forward);
        } else {
            ctx.look_at(center);
            ctx.walk(WalkDirection::Forward);
        }
    } else {
        ctx.walk(WalkDirection::None);
    }
}

fn high_drop_is_reached(ctx: azalea::pathfinder::moves::IsReachedCtx) -> bool {
    let pos = ctx.position;
    let target = ctx.target;
    let on_ground = ctx.physics.on_ground();
    if azalea::pathfinder::moves::basic::descend_is_reached(ctx) {
        return true;
    }
    let tc = target.center();
    let horiz = ((pos.x - tc.x).powi(2) + (pos.z - tc.z).powi(2)).sqrt();
    on_ground && horiz <= 1.8 && (pos.y - target.y as f64).abs() <= 1.2
}

fn is_closed_bottom_trapdoor(st: azalea::block::BlockState) -> bool {
    let kind = BlockKind::from(st);
    azalea::registry::tags::blocks::TRAPDOORS.contains(&kind)
        && st.property::<azalea::block::properties::Open>() == Some(false)
        && st.property::<azalea::block::properties::TopBottom>()
            == Some(azalea::block::properties::TopBottom::Bottom)
}

fn is_dungeon_feet_passable(
    world: &azalea::pathfinder::world::CachedWorld,
    rel: azalea::pathfinder::rel_block_pos::RelBlockPos,
) -> bool {
    use azalea::physics::collision::BlockWithShape;
    if world.is_block_passable(rel) {
        return true;
    }
    let st = world.get_block_state(rel);
    (BlockKind::from(st) == BlockKind::Snow && !st.is_collision_shape_full())
        || is_closed_bottom_trapdoor(st)
}

fn is_dungeon_floor_standable(
    world: &azalea::pathfinder::world::CachedWorld,
    rel: azalea::pathfinder::rel_block_pos::RelBlockPos,
) -> bool {
    use azalea::physics::collision::BlockWithShape;
    // Fast bitset path: full/solid blocks (grass, stone, logs, top slabs) are ALWAYS standable floors
    // and NEVER bottom trapdoors or partial snow layers!
    if world.is_block_solid(rel) {
        return true;
    }
    let st = world.get_block_state(rel);
    // Closed bottom trapdoors (0.1875m) & non-full snow layers have their true standing node at `rel` itself,
    // NEVER `rel.up(1)` (which would create phantom floating mid-air nodes 1 block above snow/trapdoors).
    if is_closed_bottom_trapdoor(st) {
        return false;
    }
    if BlockKind::from(st) == BlockKind::Snow && !st.is_collision_shape_full() {
        return false;
    }
    world.is_block_standable(rel)
        || world.is_block_carpet(rel)
        || st.is_collision_shape_full()
}

fn is_dungeon_node_standable(
    world: &azalea::pathfinder::world::CachedWorld,
    node: azalea::pathfinder::rel_block_pos::RelBlockPos,
) -> bool {
    if !world.is_block_passable(node.up(1)) {
        return false;
    }
    let feet_passable_fast = world.is_block_passable(node);
    if feet_passable_fast {
        return is_dungeon_floor_standable(world, node.down(1));
    }
    let st = world.get_block_state(node);
    let is_bottom_trapdoor = is_closed_bottom_trapdoor(st);
    if is_bottom_trapdoor {
        return true;
    }
    use azalea::physics::collision::BlockWithShape;
    let is_partial_snow = BlockKind::from(st) == BlockKind::Snow && !st.is_collision_shape_full();
    if !is_partial_snow {
        return false;
    }
    is_dungeon_floor_standable(world, node.down(1)) && world.is_block_passable(node.up(2))
}

fn execute_dungeon_walk_move(mut ctx: azalea::pathfinder::moves::ExecuteCtx) {
    let center = ctx.target.center();
    ctx.look_at(center);
    ctx.jump_if_in_water();
    if ctx.target.y < ctx.start.y {
        // Walk steadily when stepping down onto lower bridge tiles / ledges to avoid overshooting off the edge
        ctx.walk(WalkDirection::Forward);
    } else {
        ctx.sprint(SprintDirection::Forward);
    }
    if ctx.physics.horizontal_collision && ctx.physics.on_ground() {
        ctx.jump();
    }
}

fn execute_dungeon_ascend_move(mut ctx: azalea::pathfinder::moves::ExecuteCtx) {
    let center = ctx.target.center();
    ctx.look_at(center);
    ctx.walk(WalkDirection::Forward);
    ctx.jump_if_in_water();
    let horiz =
        ((ctx.position.x - center.x).powi(2) + (ctx.position.z - center.z).powi(2)).sqrt();
    if ctx.physics.on_ground()
        && ctx.position.y < ctx.target.y as f64 - 0.15
        && (horiz <= 1.35 || ctx.physics.horizontal_collision)
    {
        ctx.jump();
    }
}

fn dungeon_move_is_reached(ctx: azalea::pathfinder::moves::IsReachedCtx) -> bool {
    let pos = ctx.position;
    let target = ctx.target;
    let on_ground = ctx.physics.on_ground();
    if azalea::pathfinder::moves::default_is_reached(ctx) {
        return true;
    }
    let tc = target.center();
    let horiz = ((pos.x - tc.x).powi(2) + (pos.z - tc.z).powi(2)).sqrt();
    horiz <= 0.55
        && pos.y >= target.y as f64 - 0.55
        && pos.y <= target.y as f64 + 0.95
        && on_ground
}

/// Dungeon Noel successor function (Stages 1..=9):
/// - Uses `basic::basic_move` (NO reckless `parkour_move` leaps off bridges onto birch-log cliff slopes!)
/// - Fast bitset guards skip >95% of `get_block_state` calls so A* completes 65-100m curved bridges in <200ms
///   instead of timing out into dead-end partial paths down cliff cones!
/// - Strips broken `bottom_trapdoor.up(1)` edges and traverses closed bottom trapdoor bridges & snow layers (1..=8) at true Y.
fn dungeon_noel_move(
    ctx: &mut azalea::pathfinder::moves::PathfinderCtx,
    pos: azalea::pathfinder::rel_block_pos::RelBlockPos,
) {
    let edges_before = ctx.edges.len();
    azalea::pathfinder::moves::basic::basic_move(ctx, pos);

    // Fast-path filter: only inspect `get_block_state(t.down(1))` when `t.down(1)` is NOT a solid block
    // (solid blocks like grass/stone/logs/top slabs are never bottom trapdoors).
    {
        let world = ctx.world;
        let mut write_idx = edges_before;
        for read_idx in edges_before..ctx.edges.len() {
            let t = ctx.edges[read_idx].movement.target;
            let below = t.down(1);
            let bogus_above_bottom_trapdoor = !world.is_block_solid(below)
                && is_closed_bottom_trapdoor(world.get_block_state(below));
            if !bogus_above_bottom_trapdoor {
                if write_idx != read_idx {
                    ctx.edges.swap(write_idx, read_idx);
                }
                write_idx += 1;
            }
        }
        ctx.edges.truncate(write_idx);
    }

    const CARDINALS: [(i16, i16); 4] = [(0, -1), (0, 1), (-1, 0), (1, 0)];
    const DIAGONALS: [(i16, i16); 4] = [(1, 1), (1, -1), (-1, 1), (-1, -1)];
    let below_is_solid = ctx.world.is_block_solid(pos.down(1));
    let standing_in_special = !ctx.world.is_block_passable(pos) || !below_is_solid;
    let can_headroom_jump = ctx.world.is_block_passable(pos.up(2));

    for (dx, dz) in CARDINALS {
        // 1. Same-level walk onto closed bottom trapdoor bridges / snow layers (2..=8) / special walkable tiles
        let flat = pos + azalea::pathfinder::rel_block_pos::RelBlockPos::new(dx, 0, dz);
        let already_has_flat = ctx.edges[edges_before..]
            .iter()
            .any(|e| e.movement.target == flat);
        if !already_has_flat
            && !ctx.world.is_block_passable(flat)
            && is_dungeon_node_standable(ctx.world, flat)
        {
            ctx.edges.push(azalea::pathfinder::astar::Edge {
                movement: azalea::pathfinder::astar::Movement {
                    target: flat,
                    data: azalea::pathfinder::moves::MoveData {
                        execute: &execute_dungeon_walk_move,
                        is_reached: &dungeon_move_is_reached,
                    },
                },
                cost: azalea::pathfinder::costs::SPRINT_ONE_BLOCK_COST + 0.05,
            });
        }

        // 2. Ascend +1 onto bridge trapdoors / wood logs / snow / slabs / stairs from ANY standable floor
        if can_headroom_jump {
            let up1 = pos + azalea::pathfinder::rel_block_pos::RelBlockPos::new(dx, 1, dz);
            let already_has_up1 = ctx.edges[edges_before..]
                .iter()
                .any(|e| e.movement.target == up1);
            if !already_has_up1
                && (standing_in_special || !ctx.world.is_block_passable(up1))
                && is_dungeon_node_standable(ctx.world, up1)
            {
                let cost = azalea::pathfinder::costs::SPRINT_ONE_BLOCK_COST
                    + azalea::pathfinder::costs::JUMP_PENALTY
                    + *azalea::pathfinder::costs::JUMP_ONE_BLOCK_COST
                    + 0.15;
                ctx.edges.push(azalea::pathfinder::astar::Edge {
                    movement: azalea::pathfinder::astar::Movement {
                        target: up1,
                        data: azalea::pathfinder::moves::MoveData {
                            execute: &execute_dungeon_ascend_move,
                            is_reached: &dungeon_move_is_reached,
                        },
                    },
                    cost,
                });
            }
        }

        // 3. Descend 1..=3 blocks ONLY through truly passable air `flat` onto trapdoors / snow / logs / slabs
        if ctx.world.is_block_passable(flat) && ctx.world.is_block_passable(flat.up(1)) {
            for drop_d in 1i32..=3 {
                let land = flat.down(drop_d);
                if !ctx.world.is_block_passable(land) {
                    if is_dungeon_node_standable(ctx.world, land) {
                        let already_has_land = ctx.edges[edges_before..]
                            .iter()
                            .any(|e| e.movement.target == land);
                        if !already_has_land {
                            let fall_cost = azalea::pathfinder::costs::FALL_N_BLOCKS_COST
                                .get(drop_d as usize)
                                .copied()
                                .unwrap_or(4.0);
                            let cost = azalea::pathfinder::costs::WALK_OFF_BLOCK_COST
                                + fall_cost.max(azalea::pathfinder::costs::CENTER_AFTER_FALL_COST)
                                + 0.15;
                            ctx.edges.push(azalea::pathfinder::astar::Edge {
                                movement: azalea::pathfinder::astar::Movement {
                                    target: land,
                                    data: azalea::pathfinder::moves::MoveData {
                                        execute: &execute_dungeon_walk_move,
                                        is_reached: &dungeon_move_is_reached,
                                    },
                                },
                                cost,
                            });
                        }
                    }
                    break;
                }
            }
        }
    }

    // 4. Diagonal walk across closed bottom trapdoors / snow layers (2..=8) and trapdoor-snow corners
    for (dx, dz) in DIAGONALS {
        let diag = pos + azalea::pathfinder::rel_block_pos::RelBlockPos::new(dx, 0, dz);
        let already_has_diag = ctx.edges[edges_before..]
            .iter()
            .any(|e| e.movement.target == diag);
        if already_has_diag || !is_dungeon_node_standable(ctx.world, diag) {
            continue;
        }
        let side_x = pos + azalea::pathfinder::rel_block_pos::RelBlockPos::new(dx, 0, 0);
        let side_z = pos + azalea::pathfinder::rel_block_pos::RelBlockPos::new(0, 0, dz);
        let corners_ok = is_dungeon_feet_passable(ctx.world, side_x)
            && ctx.world.is_block_passable(side_x.up(1))
            && is_dungeon_feet_passable(ctx.world, side_z)
            && ctx.world.is_block_passable(side_z.up(1));
        if corners_ok {
            ctx.edges.push(azalea::pathfinder::astar::Edge {
                movement: azalea::pathfinder::astar::Movement {
                    target: diag,
                    data: azalea::pathfinder::moves::MoveData {
                        execute: &execute_dungeon_walk_move,
                        is_reached: &dungeon_move_is_reached,
                    },
                },
                cost: azalea::pathfinder::costs::SPRINT_ONE_BLOCK_COST * std::f32::consts::SQRT_2
                    + 0.12,
            });
        }
    }

    // 5. Gentle +0.15 edge nudge (tiny so bridges stay cheaper than cliff detours,
    //    while still preferring the center lane of 3-wide bridges!)
    let world = ctx.world;
    for edge in &mut ctx.edges[edges_before..] {
        let t = edge.movement.target;
        let near_drop = CARDINALS.iter().any(|&(cx, cz)| {
            let adj = t + azalea::pathfinder::rel_block_pos::RelBlockPos::new(cx, 0, cz);
            world.is_block_passable(adj)
                && world.is_block_passable(adj.down(1))
                && world.is_block_passable(adj.down(2))
                && world.is_block_passable(adj.down(3))
        });
        if near_drop {
            edge.cost += 0.15;
        }
    }
}

/// Dungeon Noel Stage 9 successor function: snow/wood traversal + high-drop cliff descent (4..=120 blocks).
fn dungeon_noel_high_drop_move(
    ctx: &mut azalea::pathfinder::moves::PathfinderCtx,
    pos: azalea::pathfinder::rel_block_pos::RelBlockPos,
) {
    dungeon_noel_move(ctx, pos);

    const DIRS: [(i16, i16); 4] = [(0, -1), (0, 1), (-1, 0), (1, 0)];
    for (dx, dz) in DIRS {
        let step1 = pos + azalea::pathfinder::rel_block_pos::RelBlockPos::new(dx, 0, dz);
        if !is_dungeon_feet_passable(ctx.world, step1) || !ctx.world.is_block_passable(step1.up(1))
        {
            continue;
        }
        let fall1 = ctx.world.fall_distance(step1);
        if (4..=120).contains(&fall1) {
            let landing = step1.down(fall1 as i32);
            if ctx.world.is_standable(landing) || is_dungeon_node_standable(ctx.world, landing) {
                let fall_cost = azalea::pathfinder::costs::FALL_N_BLOCKS_COST
                    .get(fall1 as usize)
                    .copied()
                    .unwrap_or(f32::INFINITY);
                if fall_cost.is_finite() {
                    let cost = azalea::pathfinder::costs::WALK_OFF_BLOCK_COST
                        + fall_cost.max(azalea::pathfinder::costs::CENTER_AFTER_FALL_COST);
                    ctx.edges.push(azalea::pathfinder::astar::Edge {
                        movement: azalea::pathfinder::astar::Movement {
                            target: landing,
                            data: azalea::pathfinder::moves::MoveData {
                                execute: &execute_high_drop_move,
                                is_reached: &high_drop_is_reached,
                            },
                        },
                        cost,
                    });
                }
            }
        }
        let step2 = pos + azalea::pathfinder::rel_block_pos::RelBlockPos::new(dx * 2, 0, dz * 2);
        if is_dungeon_feet_passable(ctx.world, step2) && ctx.world.is_block_passable(step2.up(1)) {
            let fall2 = ctx.world.fall_distance(step2);
            if (4..=120).contains(&fall2) && fall1 >= fall2 {
                let landing2 = step2.down(fall2 as i32);
                if ctx.world.is_standable(landing2)
                    || is_dungeon_node_standable(ctx.world, landing2)
                {
                    let fall_cost = azalea::pathfinder::costs::FALL_N_BLOCKS_COST
                        .get(fall2 as usize)
                        .copied()
                        .unwrap_or(f32::INFINITY);
                    if fall_cost.is_finite() {
                        let cost = azalea::pathfinder::costs::WALK_OFF_BLOCK_COST
                            + azalea::pathfinder::costs::WALK_ONE_BLOCK_COST
                            + fall_cost.max(azalea::pathfinder::costs::CENTER_AFTER_FALL_COST);
                        ctx.edges.push(azalea::pathfinder::astar::Edge {
                            movement: azalea::pathfinder::astar::Movement {
                                target: landing2,
                                data: azalea::pathfinder::moves::MoveData {
                                    execute: &execute_high_drop_move,
                                    is_reached: &high_drop_is_reached,
                                },
                            },
                            cost,
                        });
                    }
                }
            }
        }
    }
}

/// Exclusive Map 6 & Map 8 mine successor function:
/// Preserves 100% of native Azalea `default_move` AND additionally permits stepping/jumping
/// down tall cliffs/drops (`4..=120` blocks) onto safe solid ground (never void or unstandable).
fn map6_map8_high_drop_move(
    ctx: &mut azalea::pathfinder::moves::PathfinderCtx,
    pos: azalea::pathfinder::rel_block_pos::RelBlockPos,
) {
    azalea::pathfinder::moves::default_move(ctx, pos);

    const DIRS: [(i16, i16); 4] = [(0, -1), (0, 1), (-1, 0), (1, 0)];
    for (dx, dz) in DIRS {
        let step1 = pos + azalea::pathfinder::rel_block_pos::RelBlockPos::new(dx, 0, dz);
        if !ctx.world.is_passable(step1) {
            continue;
        }

        // 1. Direct step-off cliff/drop (4..=120 blocks down onto safe standable ground)
        let fall1 = ctx.world.fall_distance(step1);
        if (4..=120).contains(&fall1) {
            let landing = step1.down(fall1 as i32);
            if ctx.world.is_standable(landing) {
                let fall_cost = azalea::pathfinder::costs::FALL_N_BLOCKS_COST
                    .get(fall1 as usize)
                    .copied()
                    .unwrap_or(f32::INFINITY);
                if fall_cost.is_finite() {
                    let cost = azalea::pathfinder::costs::WALK_OFF_BLOCK_COST
                        + fall_cost.max(azalea::pathfinder::costs::CENTER_AFTER_FALL_COST);
                    ctx.edges.push(azalea::pathfinder::astar::Edge {
                        movement: azalea::pathfinder::astar::Movement {
                            target: landing,
                            data: azalea::pathfinder::moves::MoveData {
                                execute: &execute_high_drop_move,
                                is_reached: &high_drop_is_reached,
                            },
                        },
                        cost,
                    });
                }
            }
        }

        // 2. Step/jump 2 blocks out over a 1-block overhang/ledge into a 4..=120 block drop
        let step2 = pos + azalea::pathfinder::rel_block_pos::RelBlockPos::new(dx * 2, 0, dz * 2);
        if ctx.world.is_passable(step2) {
            let fall2 = ctx.world.fall_distance(step2);
            if (4..=120).contains(&fall2) && fall1 >= fall2 {
                let landing2 = step2.down(fall2 as i32);
                if ctx.world.is_standable(landing2) {
                    let fall_cost = azalea::pathfinder::costs::FALL_N_BLOCKS_COST
                        .get(fall2 as usize)
                        .copied()
                        .unwrap_or(f32::INFINITY);
                    if fall_cost.is_finite() {
                        let cost = azalea::pathfinder::costs::WALK_OFF_BLOCK_COST
                            + azalea::pathfinder::costs::WALK_ONE_BLOCK_COST
                            + fall_cost.max(azalea::pathfinder::costs::CENTER_AFTER_FALL_COST);
                        ctx.edges.push(azalea::pathfinder::astar::Edge {
                            movement: azalea::pathfinder::astar::Movement {
                                target: landing2,
                                data: azalea::pathfinder::moves::MoveData {
                                    execute: &execute_high_drop_move,
                                    is_reached: &high_drop_is_reached,
                                },
                            },
                            cost,
                        });
                    }
                }
            }
        }
    }
}

/// 100% Native Azalea Baritone A* navigator (delegates to `navigate_to_coord_opts` with `allow_high_drop = false`).
async fn navigate_to_coord(
    bot: &Client,
    manager: &Arc<BotManager>,
    runner: &AccountRunner,
    session_id: u64,
    dest: Coord,
    arrival_radius: f64,
    label: &str,
) -> bool {
    navigate_to_coord_opts(bot, manager, runner, session_id, dest, arrival_radius, label, false)
        .await
}

/// Native Azalea Baritone A* navigator with optional Map 6 / Map 8 exclusive high-drop cliff descent
/// + guaranteed velocity/knockback protection (`anti_knockback = true`) during descent.
#[allow(clippy::too_many_arguments)]
async fn navigate_to_coord_opts(
    bot: &Client,
    manager: &Arc<BotManager>,
    runner: &AccountRunner,
    session_id: u64,
    dest: Coord,
    arrival_radius: f64,
    label: &str,
    allow_high_drop: bool,
) -> bool {
    if allow_high_drop {
        bot.set_anti_knockback(true, 0.0, 0.0);
    }

    let result = async {
        let nav_gen = runner.next_nav_gen();
        apply_bot_power_profile(bot, runner, 30, 20, 8);
        let target_vec = dest.to_vec3();
        let target_block = dest.to_block_pos();
        let tight_goal = arrival_radius <= 1.2;
        let acc_meta = manager.get_account(&runner.account_id);

        let make_opts = |min_s: u64, max_s: u64| {
            let opts = PathfinderOpts::new()
                .allow_mining(false)
                .retry_on_no_path(false)
                .min_timeout(PathfinderTimeout::Time(Duration::from_secs(min_s)))
                .max_timeout(PathfinderTimeout::Time(Duration::from_secs(max_s)));
            if allow_high_drop {
                opts.successors_fn(map6_map8_high_drop_move)
            } else {
                opts
            }
        };
        let std_opts = make_opts(1, 5);

        let init_pos = bot.position();
        let mut recorded_trail: Vec<Coord> = vec![Coord::new(init_pos.x, init_pos.y, init_pos.z)];
        let mut visited_cells: std::collections::HashMap<(i32, i32), u32> =
            std::collections::HashMap::with_capacity(256);
        let mut best_dist = init_pos.distance_to(target_vec);
        let mut recovery_step: u32 = 0;
        let mut last_stall_pos: Option<Vec3> = None;
        let mut last_diag_log_at: Option<Instant> = None;
        let mut escape_round: u32 = 0;
        let mut total_escapes: u32 = 0;

        // Ensure no stale StopPathfindingEvent is pending from a prior action
        stop_pathfinding_clean(bot).await;

        // Wait briefly (up to 900ms) for chunks in the direction of `target_vec` to load after `/warps`
        // so native Azalea A* immediately sees the direct path toward the mine instead of heading the wrong way!
        if best_dist > 10.0 {
            let dx = target_vec.x - init_pos.x;
            let dz = target_vec.z - init_pos.z;
            let hlen = (dx * dx + dz * dz).sqrt().max(0.1);
            let probe_d = hlen.min(28.0);
            let probe_bp = BlockPos::new(
                (init_pos.x + (dx / hlen) * probe_d).floor() as i32,
                init_pos.y.floor() as i32,
                (init_pos.z + (dz / hlen) * probe_d).floor() as i32,
            );
            let wait_deadline = Instant::now() + Duration::from_millis(900);
            while Instant::now() < wait_deadline {
                if !runner.is_nav_valid(bot, session_id, nav_gen) {
                    return false;
                }
                let target_loaded = hlen <= 96.0 && is_chunk_loaded_at(bot, target_block);
                if target_loaded || is_chunk_loaded_at(bot, probe_bp) {
                    break;
                }
                sleep(Duration::from_millis(80)).await;
            }
        }

        // NATIVE AZALEA PATHFINDER (Baritone A* + automatic chunk streaming; high drops enabled ONLY for Map 6 & 8):
        loop {
            if !runner.is_nav_valid(bot, session_id, nav_gen) {
                return false;
            }

            let pos = bot.position();
            let horiz = ((pos.x - target_vec.x).powi(2) + (pos.z - target_vec.z).powi(2)).sqrt();
            let dy = (pos.y - target_vec.y).abs();

            if is_reached_destination(pos, target_vec, arrival_radius, tight_goal) {
                stop_pathfinding_clean(bot).await;
                if tight_goal {
                    align_exact_xz(bot, runner, session_id, nav_gen, target_vec).await;
                }
                return true;
            }

            let leg_start_pos = pos;
            let outcome = match recovery_step {
                // 0: BlockPosGoal — streams partial paths smoothly across unlimited chunks
                0 => {
                    goto_leg_with_progress(
                        bot,
                        manager,
                        acc_meta.as_ref(),
                        runner,
                        session_id,
                        nav_gen,
                        BlockPosGoal(target_block),
                        std_opts.clone(),
                        Duration::from_secs(12),
                        target_vec,
                        label,
                        &mut recorded_trail,
                        &mut visited_cells,
                    )
                    .await
                }
                // 1: XZGoal — ignores Y heuristic to route around cliffs/hills
                1 => {
                    let xz_opts = make_opts(1, 5);
                    if horiz > 5.0 {
                        goto_leg_with_progress(
                            bot,
                            manager,
                            acc_meta.as_ref(),
                            runner,
                            session_id,
                            nav_gen,
                            XZGoal {
                                x: target_block.x,
                                z: target_block.z,
                            },
                            xz_opts,
                            Duration::from_secs(12),
                            target_vec,
                            label,
                            &mut recorded_trail,
                            &mut visited_cells,
                        )
                        .await
                    } else {
                        goto_leg_with_progress(
                            bot,
                            manager,
                            acc_meta.as_ref(),
                            runner,
                            session_id,
                            nav_gen,
                            RadiusGoal::new(target_vec, arrival_radius.max(1.8) as f32),
                            xz_opts,
                            Duration::from_secs(10),
                            target_vec,
                            label,
                            &mut recorded_trail,
                            &mut visited_cells,
                        )
                        .await
                    }
                }
                // 2: Extended-budget BlockPosGoal (10s max_timeout)
                2 => {
                    if let Some(ref acc) = acc_meta {
                        manager.log_acc(
                            &acc.id,
                            &acc.username,
                            "system",
                            format!(
                                "Azalea đang tính đường mở rộng tới {label}... (còn {:.1}m)",
                                pos.distance_to(target_vec)
                            ),
                        );
                    }
                    let deep_opts = make_opts(2, 10);
                    goto_leg_with_progress(
                        bot,
                        manager,
                        acc_meta.as_ref(),
                        runner,
                        session_id,
                        nav_gen,
                        BlockPosGoal(target_block),
                        deep_opts,
                        Duration::from_secs(15),
                        target_vec,
                        label,
                        &mut recorded_trail,
                        &mut visited_cells,
                    )
                    .await
                }
                // 3: RadiusGoal
                3 => {
                    let rad_opts = make_opts(1, 5);
                    goto_leg_with_progress(
                        bot,
                        manager,
                        acc_meta.as_ref(),
                        runner,
                        session_id,
                        nav_gen,
                        RadiusGoal::new(target_vec, arrival_radius.max(2.0) as f32),
                        rad_opts,
                        Duration::from_secs(10),
                        target_vec,
                        label,
                        &mut recorded_trail,
                        &mut visited_cells,
                    )
                    .await
                }
                // 4..=11: Lateral escape XZGoal (preferring unvisited cells)
                4..=11 => {
                    const ANGLES: [f64; 8] = [60.0, -60.0, 105.0, -105.0, 145.0, -145.0, 180.0, 35.0];
                    let step = if horiz > 12.0 {
                        36.0 + (escape_round.min(3) as f64) * 8.0
                    } else {
                        10.0
                    };
                    let dx = target_vec.x - pos.x;
                    let dz = target_vec.z - pos.z;
                    let len = horiz.max(0.1);

                    let idx_base = ((recovery_step - 4) + escape_round * 3) as usize;
                    let mut best_angle = ANGLES[idx_base % ANGLES.len()];
                    let mut best_score = u32::MAX;
                    for k in 0..4usize {
                        let ang = ANGLES[(idx_base + k * 2) % ANGLES.len()];
                        let (sin_a, cos_a) = ang.to_radians().sin_cos();
                        let ux = (dx / len) * cos_a - (dz / len) * sin_a;
                        let uz = (dx / len) * sin_a + (dz / len) * cos_a;
                        let mut visits: u32 = 0;
                        for frac in [0.35_f64, 0.70, 1.0] {
                            let sx = (pos.x + ux * step * frac).floor() as i32;
                            let sz = (pos.z + uz * step * frac).floor() as i32;
                            visits = visits.saturating_add(
                                *visited_cells
                                    .get(&(sx.div_euclid(8), sz.div_euclid(8)))
                                    .unwrap_or(&0),
                            );
                        }
                        if visits < best_score {
                            best_score = visits;
                            best_angle = ang;
                        }
                    }

                    let (sin_a, cos_a) = best_angle.to_radians().sin_cos();
                    let ux = (dx / len) * cos_a - (dz / len) * sin_a;
                    let uz = (dx / len) * sin_a + (dz / len) * cos_a;
                    let gx = (pos.x + ux * step).floor() as i32;
                    let gz = (pos.z + uz * step).floor() as i32;

                    if let Some(ref acc) = acc_meta {
                        manager.log_acc(
                            &acc.id,
                            &acc.username,
                            "system",
                            format!(
                                "Azalea đang vòng tránh vật cản ({best_angle:+.0}°, {step:.0}m) tới ({gx}, {gz})..."
                            ),
                        );
                    }

                    let unstick_opts = make_opts(1, 4);
                    goto_leg_with_progress(
                        bot,
                        manager,
                        acc_meta.as_ref(),
                        runner,
                        session_id,
                        nav_gen,
                        XZGoal { x: gx, z: gz },
                        unstick_opts,
                        Duration::from_secs(10),
                        target_vec,
                        label,
                        &mut recorded_trail,
                        &mut visited_cells,
                    )
                    .await
                }
                _ => {
                    stop_pathfinding_clean(bot).await;
                    if tight_goal && horiz <= 2.4 && dy <= 1.5 {
                        align_exact_xz(bot, runner, session_id, nav_gen, target_vec).await;
                        let after = bot.position();
                        if is_reached_destination(after, target_vec, arrival_radius.max(0.95), true) {
                            return true;
                        }
                    }
                    return false;
                }
            };

            if matches!(outcome, GotoLegOutcome::Cancelled)
                || !runner.is_nav_valid(bot, session_id, nav_gen)
            {
                return false;
            }

            let new_pos = bot.position();
            let new_dist = new_pos.distance_to(target_vec);

            if is_reached_destination(new_pos, target_vec, arrival_radius, tight_goal) {
                stop_pathfinding_clean(bot).await;
                if tight_goal {
                    align_exact_xz(bot, runner, session_id, nav_gen, target_vec).await;
                }
                return true;
            }

            let moved_this_leg = new_pos.distance_to(leg_start_pos);
            let progress_eps = if best_dist <= 8.0 { 0.40 } else { 1.5 };

            if new_dist < best_dist - progress_eps {
                best_dist = new_dist;
                recovery_step = 0;
                last_stall_pos = None;
                escape_round = 0;
            } else if recovery_step >= 4 && moved_this_leg >= 6.0 {
                total_escapes += 1;
                escape_round += 1;
                if total_escapes >= 14 {
                    stop_pathfinding_clean(bot).await;
                    return false;
                }
                recovery_step = 0;
            } else {
                if recovery_step == 0 {
                    if last_diag_log_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(20))
                        && let Some(ref acc) = acc_meta
                    {
                        last_diag_log_at = Some(Instant::now());
                        let diag = describe_nav_surroundings(bot, new_pos, target_block);
                        manager.log_acc(
                            &acc.id,
                            &acc.username,
                            "warn",
                            format!(
                                "Azalea gặp vật cản tại ({:.1}, {:.1}, {:.1}) còn {:.1}m ({diag}) — đang tự chuyển hướng vòng tránh...",
                                new_pos.x, new_pos.y, new_pos.z, new_dist
                            ),
                        );
                    }
                    if last_stall_pos.is_some_and(|p| p.distance_to(new_pos) <= 5.0) {
                        recovery_step = 4 + (escape_round % 6);
                    } else {
                        last_stall_pos = Some(new_pos);
                        recovery_step = 1;
                    }
                } else {
                    recovery_step += 1;
                }
            }
            stop_pathfinding_clean(bot).await;
            sleep(Duration::from_millis(180)).await;
        }
    }
    .await;

    if allow_high_drop && runner.is_session_valid(bot, session_id) {
        bot.set_anti_knockback(manager.get_settings().anti_knockback_enabled, 0.0, 0.0);
    }
    result
}

async fn goto_with_sprint<G: azalea::pathfinder::goals::Goal + 'static>(
    bot: &Client,
    goal: G,
    opts: PathfinderOpts,
    timeout: Duration,
) -> Result<(), tokio::time::error::Elapsed> {
    let res = tokio::time::timeout(timeout, bot.goto_with_opts(goal, opts)).await;
    if res.is_err() {
        stop_pathfinding_clean(bot).await;
    }
    res
}

/// Automatic background task: runs `/hoisuc` every 30 minutes (configurable in Settings).
fn start_auto_hoisuc_loop(
    bot: Client,
    manager: Arc<BotManager>,
    runner: Arc<AccountRunner>,
    session_id: u64,
) {
    let mut rt = runner.inner.lock();
    if rt.hoisuc_task.is_some() {
        return;
    }

    let mgr = Arc::clone(&manager);
    let rnr = Arc::clone(&runner);
    let handle = tokio::spawn(async move {
        // Brief settle delay after joining cluster, then run `/hoisuc` and repeat every 30 minutes (default)
        sleep(Duration::from_secs(15)).await;
        loop {
            if !rnr.is_session_valid(&bot, session_id) {
                break;
            }
            let settings = mgr.get_settings();
            if settings.auto_hoisuc_enabled {
                // Wait gently if a GUI or sensitive task is active so we never disturb Enchant/Reforge/PV
                for _ in 0..12 {
                    if !rnr.is_session_valid(&bot, session_id) {
                        return;
                    }
                    let busy_phase = {
                        let rt = rnr.inner.lock();
                        rt.dang_thuc_thi_vao_dao
                            || matches!(
                                rt.phase.as_str(),
                                "warping" | "collecting" | "guild_task" | "enchanting" | "reforging"
                            )
                    };
                    let container_open = bot
                        .get_component::<Inventory>()
                        .is_some_and(|inv| inv.container_menu.is_some());
                    if !busy_phase && !container_open {
                        break;
                    }
                    sleep(Duration::from_secs(5)).await;
                }
                if !rnr.is_session_valid(&bot, session_id) {
                    break;
                }
                bot.chat("/hoisuc".to_string());
                if let Some(acc) = mgr.get_account(&rnr.account_id) {
                    let mins = settings.auto_hoisuc_interval_mins.max(1);
                    mgr.log_acc(
                        &acc.id,
                        &acc.username,
                        "system",
                        format!("💚 Tự động gửi /hoisuc (chu kỳ {mins} phút)."),
                    );
                }
            }

            let wait_secs = if settings.auto_hoisuc_enabled {
                settings.auto_hoisuc_interval_mins.max(1) * 60
            } else {
                60
            };
            let mut waited = 0u64;
            while waited < wait_secs {
                let step = (wait_secs - waited).min(30);
                sleep(Duration::from_secs(step)).await;
                waited += step;
                if !rnr.is_session_valid(&bot, session_id) {
                    return;
                }
            }
        }
    });

    rt.hoisuc_task = Some(handle);
}

/// Deposits all 27 main inventory slots (slots 0..27 of player inventory, strictly EXCLUDING the 9 hotbar slots)
/// into `/pv 1`..`/pv 4` in order until main inventory is empty or all 4 PVs are full.
/// Uses Shift-Click first with an automatic Left-Click fallback for PlayerVaults servers that rate-limit Shift-Click.
async fn deposit_main_inventory_to_pvs(
    bot: &Client,
    manager: &Arc<BotManager>,
    runner: &Arc<AccountRunner>,
    session_id: u64,
) -> usize {
    let Some(acc) = manager.get_account(&runner.account_id) else {
        return 0;
    };
    if !runner.is_session_valid(bot, session_id) {
        return 0;
    }

    let has_any_main = bot.get_component::<Inventory>().is_some_and(|inv| {
        let player_inv = &inv.inventory_menu.as_player().inventory;
        player_inv.len() >= 27 && player_inv[..27].iter().any(|s| !s.is_empty())
    });
    if !has_any_main {
        return 0;
    }

    let prev_waiting_warp = {
        let mut rt = runner.inner.lock();
        let w = rt.waiting_for_warp_menu;
        rt.waiting_for_warp_menu = false;
        w
    };

    manager.log_acc(
        &acc.id,
        &acc.username,
        "system",
        "Đang tự động cất 27 ô kho đồ chính vào /pv 1–4 (giữ nguyên thanh hotbar)...",
    );

    let mut total_moved = 0usize;
    let mut remaining_main: usize = 27;

    for pv_num in 1u8..=4 {
        if remaining_main == 0 || !runner.is_session_valid(bot, session_id) {
            break;
        }

        // Close any stray open container before running /pv
        let cur_h = bot.get_inventory();
        if cur_h.id() != 0 {
            cur_h.close();
            sleep(Duration::from_millis(250)).await;
        }

        bot.ecs
            .lock()
            .entity_mut(bot.entity)
            .insert(WaitingForInventoryOpen);
        bot.chat(format!("/pv {pv_num}"));

        let Some(handle) = bot.wait_for_container_open(Some(80)).await else {
            continue;
        };
        sleep(Duration::from_millis(380)).await;
        if !runner.is_session_valid(bot, session_id) {
            handle.close();
            break;
        }

        let all_slots = handle.slots().unwrap_or_default();
        let pv_slots_len = all_slots.len().saturating_sub(36);
        if pv_slots_len == 0 {
            handle.close();
            sleep(Duration::from_millis(250)).await;
            continue;
        }

        let mut moved_in_pv = 0usize;
        // Strictly iterate ONLY the 27 main inventory slots (0..27); NEVER touch hotbar (27..36)
        for main_idx in 0..27usize {
            if !runner.is_session_valid(bot, session_id) {
                break;
            }
            let slot_idx = pv_slots_len + main_idx;
            let Some(slots) = handle.slots() else {
                break;
            };
            let Some(src) = slots.get(slot_idx) else {
                continue;
            };
            if src.is_empty() {
                continue;
            }
            let src_count = src.count();
            let empty_pv_slot = slots[..pv_slots_len].iter().position(|s| s.is_empty());
            let can_stack = empty_pv_slot.is_none()
                && slots[..pv_slots_len]
                    .iter()
                    .any(|s| !s.is_empty() && s.kind() == src.kind() && s.count() < 64);

            if empty_pv_slot.is_none() && !can_stack {
                continue;
            }

            // 1) Try fast Shift-Click first
            handle.shift_click(slot_idx);
            sleep(Duration::from_millis(140)).await;

            let moved_after_shift = handle
                .slots()
                .and_then(|s| s.get(slot_idx).cloned())
                .is_none_or(|st| st.is_empty() || st.count() < src_count);

            if moved_after_shift {
                moved_in_pv += 1;
                total_moved += 1;
                continue;
            }

            // 2) Fallback: explicit Left-Click pickup -> Left-Click into an empty PV slot
            let fresh_empty = handle
                .slots()
                .and_then(|s| s[..pv_slots_len].iter().position(|st| st.is_empty()));
            if let Some(dst_slot) = fresh_empty {
                handle.left_click(slot_idx);
                sleep(Duration::from_millis(110)).await;
                handle.left_click(dst_slot);
                sleep(Duration::from_millis(150)).await;

                let moved_after_pick = handle
                    .slots()
                    .and_then(|s| s.get(slot_idx).cloned())
                    .is_none_or(|st| st.is_empty() || st.count() < src_count);
                if moved_after_pick {
                    moved_in_pv += 1;
                    total_moved += 1;
                } else {
                    // Return any carried cursor item safely back to source slot
                    handle.left_click(slot_idx);
                    sleep(Duration::from_millis(100)).await;
                }
            }
        }

        // Measure remaining non-empty main inventory slots directly from live container slots
        if let Some(slots) = handle.slots()
            && slots.len() >= pv_slots_len + 27
        {
            remaining_main = slots[pv_slots_len..pv_slots_len + 27]
                .iter()
                .filter(|s| !s.is_empty())
                .count();
        }

        handle.close();
        if moved_in_pv > 0 {
            manager.log_acc(
                &acc.id,
                &acc.username,
                "system",
                format!("Auto Cất PV: đã chuyển {moved_in_pv} ô vào /pv {pv_num} (còn {remaining_main} ô trong kho chính)."),
            );
        }
        sleep(Duration::from_millis(320)).await;
    }

    {
        let mut rt = runner.inner.lock();
        if rt.session_id == session_id {
            rt.waiting_for_warp_menu = prev_waiting_warp;
        }
    }

    if total_moved > 0 {
        manager.log_acc(
            &acc.id,
            &acc.username,
            "success",
            format!("Hoàn tất cất {total_moved} ô từ kho đồ chính vào /pv 1–4 (giữ nguyên thanh hotbar)."),
        );
    }
    manager.emit_state();
    total_moved
}

/// Automatically deposits all 27 main inventory slots (excluding hotbar) into PV 1–4 when full.
fn start_auto_pv_deposit_loop(
    bot: Client,
    manager: Arc<BotManager>,
    runner: Arc<AccountRunner>,
    session_id: u64,
) {
    let mut rt = runner.inner.lock();
    if rt.auto_pv_task.is_some() {
        return;
    }

    let mgr = Arc::clone(&manager);
    let rnr = Arc::clone(&runner);
    let handle = tokio::spawn(async move {
        let mut full_pv_cooldown_until: Option<Instant> = None;
        let mut poll_secs: u64 = 4;

        loop {
            sleep(Duration::from_secs(poll_secs)).await;
            if !rnr.is_session_valid(&bot, session_id) {
                break;
            }
            let Some(acc) = mgr.get_account(&rnr.account_id) else {
                break;
            };

            if let Some(until) = full_pv_cooldown_until
                && Instant::now() < until
            {
                poll_secs = 10;
                continue;
            }

            let (can_run, next_poll) = {
                let rt = rnr.inner.lock();
                let next = match rt.phase.as_str() {
                    "afk" | "online" | "standing" => 10,
                    "farming" | "mob_farming" | "boss_farming" | "nuker" => 4,
                    _ => 6,
                };
                let ok = !rt.dang_thuc_thi_vao_dao
                    && matches!(
                        rt.phase.as_str(),
                        "farming" | "mob_farming" | "boss_farming" | "nuker" | "online" | "afk" | "standing"
                    );
                (ok, next)
            };
            poll_secs = next_poll;
            if !can_run {
                continue;
            }

            // Check if all 27 main inventory slots (strictly excluding 9 hotbar slots) are full
            let main_full = bot.get_component::<Inventory>().is_some_and(|inv| {
                if inv.id != 0 {
                    return false;
                }
                let player_inv = &inv.inventory_menu.as_player().inventory;
                player_inv.len() >= 27 && player_inv[..27].iter().all(|s| !s.is_empty())
            });
            if !main_full {
                full_pv_cooldown_until = None;
                continue;
            }

            let total_moved = deposit_main_inventory_to_pvs(&bot, &mgr, &rnr, session_id).await;
            if total_moved > 0 {
                full_pv_cooldown_until = None;
            } else {
                full_pv_cooldown_until = Some(Instant::now() + Duration::from_secs(60));
                mgr.log_acc(
                    &acc.id,
                    &acc.username,
                    "warn",
                    "Auto Cất PV: cả 4 PV (1–4) đều đã đầy, sẽ thử lại sau 60s.",
                );
                mgr.emit_state();
            }
        }

        let mut rt = rnr.inner.lock();
        if rt.session_id == session_id {
            rt.auto_pv_task = None;
        }
    });

    rt.auto_pv_task = Some(handle);
}

/// Tracks AFK time in the AFK zone and awards +1 AFK point every 10 minutes (600s).
fn start_afk_point_tracker(
    bot: Client,
    manager: Arc<BotManager>,
    runner: Arc<AccountRunner>,
    session_id: u64,
    afk_vec: Vec3,
) {
    {
        let mut rt = runner.inner.lock();
        if let Some(h) = rt.afk_task.take() {
            h.abort();
        }
        rt.afk_entered_at = Some(Instant::now());
    }

    let mgr = Arc::clone(&manager);
    let rnr = Arc::clone(&runner);
    let handle = tokio::spawn(async move {
        let mut awarded_milestones: u64 = 0;
        let mut last_emit = Instant::now();

        loop {
            sleep(Duration::from_secs(5)).await;
            if !rnr.is_session_valid(&bot, session_id) {
                break;
            }

            let in_afk_phase = rnr.inner.lock().phase == "afk";
            if !in_afk_phase {
                let mut rt = rnr.inner.lock();
                if rt.session_id == session_id {
                    rt.afk_entered_at = None;
                }
                break;
            }

            // Confirm bot is still physically inside the AFK area
            if bot.position().distance_to(afk_vec) >= 300.0 {
                let mut rt = rnr.inner.lock();
                if rt.session_id == session_id {
                    rt.afk_entered_at = None;
                }
                break;
            }

            let elapsed_secs = {
                let rt = rnr.inner.lock();
                rt.afk_entered_at.map(|t| t.elapsed().as_secs()).unwrap_or(0)
            };
            let current_milestones = elapsed_secs / 600;
            if current_milestones > awarded_milestones {
                let delta = (current_milestones - awarded_milestones) as u32;
                awarded_milestones = current_milestones;
                let total_pts = {
                    let mut rt = rnr.inner.lock();
                    rt.afk_points = rt.afk_points.saturating_add(delta);
                    rt.afk_points
                };
                if let Some(acc) = mgr.get_account(&rnr.account_id) {
                    mgr.log_acc(
                        &acc.id,
                        &acc.username,
                        "success",
                        format!(
                            "💤 Khu AFK: đã đủ 10 phút — nhận +{delta} điểm AFK (tổng {total_pts} điểm AFK)!"
                        ),
                    );
                }
                last_emit = Instant::now();
                mgr.emit_state();
            } else if last_emit.elapsed() >= Duration::from_secs(15) {
                last_emit = Instant::now();
                mgr.emit_state();
            }
        }
    });

    runner.inner.lock().afk_task = Some(handle);
    manager.emit_state();
}

fn start_anti_afk(
    bot: Client,
    manager: Arc<BotManager>,
    runner: Arc<AccountRunner>,
    session_id: u64,
) {
    let settings = manager.get_settings();
    if !settings.anti_afk_enabled {
        return;
    }

    let mut rt = runner.inner.lock();
    if rt.anti_afk_task.is_some() {
        return;
    }

    let interval_secs = settings.anti_afk_interval_secs.max(3);
    let mgr = Arc::clone(&manager);
    let rnr = Arc::clone(&runner);
    let handle = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(interval_secs));
        interval.tick().await;
        loop {
            interval.tick().await;
            if rnr.is_shutting_down() {
                break;
            }
            if !mgr.get_settings().anti_afk_enabled {
                continue;
            }
            if rnr.is_session_valid(&bot, session_id) {
                bot.ecs
                    .lock()
                    .trigger(SwingArmEvent { entity: bot.entity });
            }
        }
    });
    rt.anti_afk_task = Some(handle);
    drop(rt);
    manager.emit_state();
}

/// Hidden automatic position & stuck watchdog:
/// - Monitors bot position every 2s.
/// - If the bot stands still for > 10 seconds while NOT at its required target coordinates,
///   automatically re-warps and walks from scratch (`force_rewarp = true`).
/// Reliable one-shot "Warp map đang chọn" & resume working helper used after
/// Guarantees the bot has actually entered the BoxMining cluster (and is NOT stuck on the main Hub
/// island around `(2971, 143, 2710)`). Retries `/boxmining` (and `/login` if still at Hub) up to 4
/// times, returning `false` if the bot is still in the Hub so callers NEVER walk or open `/warps` in Hub!
async fn ensure_in_boxmining_cluster(
    bot: &Client,
    manager: &Arc<BotManager>,
    runner: &Arc<AccountRunner>,
    session_id: u64,
    force_send_lobby_cmd: bool,
) -> bool {
    if !runner.is_session_valid(bot, session_id) {
        return false;
    }
    let Some(acc) = manager.get_account(&runner.account_id) else {
        return false;
    };
    let settings = manager.get_settings();
    let lobby_cmd = if settings.lobby_command.trim().is_empty() {
        "/boxmining".to_string()
    } else {
        settings.lobby_command.clone()
    };

    let initial_pos = bot.position();
    if !force_send_lobby_cmd && !is_at_hub(initial_pos) {
        return true;
    }

    for attempt in 1..=4u8 {
        if !wait_until_logged_in(bot, runner, session_id, Duration::from_secs(15)).await {
            return false;
        }
        let pos_before = bot.position();
        if attempt > 1 && !is_at_hub(pos_before) {
            return true;
        }

        // If still stuck in main Hub on retry, re-send /login first in case initial /login was delayed
        if attempt >= 2 && is_at_hub(pos_before) && !acc.password.is_empty() {
            let need_relogin = {
                let mut rt = runner.inner.lock();
                let ok = rt
                    .last_login_sent_at
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(6));
                if ok {
                    rt.last_login_sent_at = Some(Instant::now());
                }
                ok
            };
            if need_relogin {
                bot.chat(format!("/login {}", acc.password));
                manager.log_acc(
                    &acc.id,
                    &acc.username,
                    "system",
                    "🔐 Vẫn đang ở Hub — thử gửi lại /login trước khi vào cụm...",
                );
                sleep(Duration::from_millis(1200)).await;
                if !runner.is_session_valid(bot, session_id) {
                    return false;
                }
            }
        }

        let pos_before_cmd = bot.position();
        bot.chat(lobby_cmd.clone());
        manager.log_acc(
            &acc.id,
            &acc.username,
            "system",
            if attempt == 1 {
                format!("Dang gui lenh vao cum: {lobby_cmd}")
            } else {
                format!("🔄 Chưa vào được cụm — thử gửi lại {lobby_cmd} (lần {attempt}/4)...")
            },
        );

        let cluster_ready = wait_for_teleport_and_world_ready(
            bot,
            runner,
            session_id,
            pos_before_cmd,
            Duration::from_secs(7),
        )
        .await;
        if !cluster_ready
            && !wait_until_logged_in(bot, runner, session_id, Duration::from_secs(10)).await
        {
            return false;
        }
        if !runner.is_session_valid(bot, session_id) {
            return false;
        }

        let after_pos = bot.position();
        if !is_at_hub(after_pos) {
            // Left Hub (or was already inside BoxMining cluster!)
            if is_at_hub(pos_before_cmd) || cluster_ready || is_at_sanh(after_pos) {
                sleep(Duration::from_millis(350)).await;
            }
            return runner.is_session_valid(bot, session_id);
        }

        manager.log_acc(
            &acc.id,
            &acc.username,
            "warn",
            format!(
                "⚠️ Bot vẫn đang ở Hub ({:.1}, {:.0}, {:.1}) sau lệnh {lobby_cmd} (lần {attempt}/4) — tuyệt đối không đi bộ ở Hub!",
                after_pos.x, after_pos.y, after_pos.z
            ),
        );
        sleep(Duration::from_millis(2400)).await;
    }

    !is_at_hub(bot.position())
}

/// Auto Prestige, Auto Enchant, Auto Reforge, or whenever the watchdog detects an idle bot
/// (not mining, not warping, not moving).
async fn warp_to_selected_map_and_resume(
    bot: Client,
    manager: Arc<BotManager>,
    runner: Arc<AccountRunner>,
    session_id: u64,
    reason: &str,
) {
    if !runner.is_session_valid(&bot, session_id) {
        return;
    }
    let Some(acc) = manager.get_account(&runner.account_id) else {
        return;
    };
    let map_cfg = manager.get_map_for_account(&acc);
    if !map_cfg.released {
        return;
    }

    let target_c = effective_target_coord_for_phase(
        &acc,
        &map_cfg,
        if acc.nuker_mode { "nuker" } else { "farming" },
    );
    manager.log_acc(
        &acc.id,
        &acc.username,
        "system",
        format!(
            "🧭 {reason} — tự động chuyển sang [{}] ({:.1}, {:.1}, {:.1})...",
            map_cfg.name, target_c.x, target_c.y, target_c.z
        ),
    );

    // Halt stale mining/nuker/farm/afk loops without killing prestige_task or watchdog_task
    runner.halt_all_movement_and_loops();
    runner.inner.lock().manual_idle = false;
    stop_pathfinding_clean(&bot).await;

    // Close any lingering GUI (e.g., Prestige / Enchant / Reforge menu still closing)
    if bot
        .get_component::<Inventory>()
        .is_some_and(|inv| inv.id != 0 || inv.container_menu.is_some())
    {
        bot.get_inventory().close();
        sleep(Duration::from_millis(180)).await;
    }
    if !runner.is_session_valid(&bot, session_id) {
        return;
    }

    // Hard Hub check: if bot is still in the main Hub (or kicked back to Hub), MUST enter /boxmining first!
    if is_at_hub(bot.position()) {
        {
            let mut rt = runner.inner.lock();
            if rt.session_id == session_id {
                rt.dang_thuc_thi_vao_dao = true;
                rt.phase = "warping".to_string();
            }
        }
        manager.emit_state();
        let entered_cluster =
            ensure_in_boxmining_cluster(&bot, &manager, &runner, session_id, true).await;
        if !entered_cluster || !runner.is_session_valid(&bot, session_id) {
            let mut rt = runner.inner.lock();
            if rt.session_id == session_id {
                rt.dang_thuc_thi_vao_dao = false;
                rt.phase = "online".to_string();
            }
            drop(rt);
            manager.emit_state();
            return;
        }
    }

    if map_cfg.mode == "lobby" {
        if !is_at_sanh(bot.position()) {
            let _ = return_to_sanh_via_spawn(
                &bot,
                &manager,
                &runner,
                session_id,
                &acc.id,
                &acc.username,
                "Sảnh",
            )
            .await;
        }
        stop_pathfinding_clean(&bot).await;
        {
            let mut rt = runner.inner.lock();
            if rt.session_id == session_id {
                rt.dang_thuc_thi_vao_dao = false;
                rt.warp_selected = true;
                rt.phase = "online".to_string();
            }
        }
        manager.emit_state();
        start_anti_afk(bot, manager, runner, session_id);
        return;
    }

    if map_cfg.mode == "afk" {
        {
            let mut rt = runner.inner.lock();
            if rt.session_id == session_id {
                rt.dang_thuc_thi_vao_dao = true;
                rt.phase = "warping".to_string();
            }
        }
        manager.emit_state();
        di_vao_khu_afk(&bot, &manager, &runner, session_id, &map_cfg).await;
        {
            let mut rt = runner.inner.lock();
            if rt.session_id == session_id {
                rt.dang_thuc_thi_vao_dao = false;
            }
        }
        manager.emit_state();
        return;
    }

    // Directly open /warps inside BoxMining (up to 3 retries!) so Event::Packet(OpenScreen) clicks
    // the selected map slot, verifies teleport, navigates to target coordinates, and activates mode.
    let settings = manager.get_settings();
    let warp_cmd = if settings.warp_command.trim().is_empty() {
        "/warps".to_string()
    } else {
        settings.warp_command.clone()
    };

    for attempt in 1..=3u8 {
        if !runner.is_session_valid(&bot, session_id) {
            return;
        }
        if is_at_hub(bot.position()) {
            let ok = ensure_in_boxmining_cluster(&bot, &manager, &runner, session_id, true).await;
            if !ok {
                break;
            }
        }
        {
            let mut rt = runner.inner.lock();
            if rt.session_id != session_id {
                return;
            }
            rt.dang_thuc_thi_vao_dao = true;
            rt.phase = "warping".to_string();
            rt.warp_selected = false;
            rt.waiting_for_warp_menu = true;
            rt.autoclick_sent = false;
        }
        manager.emit_state();
        bot.chat(warp_cmd.clone());
        if attempt > 1 {
            manager.log_acc(
                &acc.id,
                &acc.username,
                "system",
                format!("🔄 Thử mở lại menu {warp_cmd} (lần {attempt}/3)..."),
            );
        }

        let wait_until = Instant::now() + Duration::from_millis(4200);
        while Instant::now() < wait_until {
            if !runner.is_session_valid(&bot, session_id) {
                return;
            }
            if runner.inner.lock().warp_selected {
                // Event::Packet(OpenScreen) clicked the warp slot and owns teleport -> navigate -> execute_map_operation.
                return;
            }
            sleep(Duration::from_millis(150)).await;
        }

        // If /warps didn't open on attempt 2, re-verify cluster via /boxmining before attempt 3!
        if attempt == 2 {
            let _ = ensure_in_boxmining_cluster(&bot, &manager, &runner, session_id, true).await;
        }
    }

    // All /warps attempts timed out -> cleanly release lock so watchdog retries without wandering!
    {
        let mut rt = runner.inner.lock();
        if rt.session_id == session_id {
            rt.dang_thuc_thi_vao_dao = false;
            rt.waiting_for_warp_menu = false;
            rt.phase = "online".to_string();
        }
    }
    manager.log_acc(
        &acc.id,
        &acc.username,
        "warn",
        format!("⚠️ Không mở được menu {warp_cmd} sau 3 lần thử — sẽ tự thử lại sau giây lát."),
    );
    manager.emit_state();
}

fn start_position_watchdog(bot: Client, manager: Arc<BotManager>, runner: Arc<AccountRunner>) {
    let mut rt = runner.inner.lock();
    if rt.watchdog_task.is_some() {
        return;
    }

    let mgr = Arc::clone(&manager);
    let rnr = Arc::clone(&runner);
    let handle = tokio::spawn(async move {
        let mut last_pos: Option<Vec3> = None;
        let mut stationary_since: Option<Instant> = None;
        let mut off_target_since: Option<Instant> = None;
        let mut last_recovery_at: Option<Instant> = None;
        let mut poll_secs: u64 = 2;

        loop {
            sleep(Duration::from_secs(poll_secs)).await;
            if rnr.is_shutting_down() {
                break;
            }
            if !bot.logged_in() {
                last_pos = None;
                stationary_since = None;
                off_target_since = None;
                poll_secs = 2;
                continue;
            }

            let (
                session_id,
                phase,
                login_started,
                has_active_task,
                warping_busy,
                death_recovering,
                manual_idle,
                autoclick_sent,
                has_mine_tool_task,
                has_nuker_task,
                has_killaura_task,
                has_afk_task,
            ) = {
                let rt = rnr.inner.lock();
                (
                    rt.session_id,
                    rt.phase.clone(),
                    rt.login_started,
                    rt.active_task_handle.is_some(),
                    rt.dang_thuc_thi_vao_dao,
                    rt.last_death_recovery_at
                        .is_some_and(|t| t.elapsed() < Duration::from_secs(28)),
                    rt.manual_idle,
                    rt.autoclick_sent,
                    rt.mine_tool_task.is_some(),
                    rt.nuker_task.is_some(),
                    rt.killaura_task.is_some(),
                    rt.afk_task.is_some(),
                )
            };

            let container_open = bot
                .get_component::<Inventory>()
                .is_some_and(|inv| inv.id != 0);

            let acc_opt = mgr.get_account(&rnr.account_id);
            let min_vd = acc_opt
                .as_ref()
                .map(|a| {
                    let m = mgr.get_map_for_account(a);
                    nuker_watch_min_view_dist(a, &m)
                })
                .unwrap_or(2);

            // Auto-adjust ECS FPS/TPS and render distance for the active phase.
            // (When mob_farming with no open GUI, start_farm_killaura manages combat vs idle rates.)
            if warping_busy {
                apply_bot_power_profile(&bot, &rnr, 25, 20, 3u8.max(min_vd));
            } else if container_open || phase != "mob_farming" {
                sync_power_profile_for_phase_with_min_vd(
                    &bot,
                    &rnr,
                    &phase,
                    container_open,
                    min_vd,
                );
            }

            // Never interrupt login startup, manual stop-move, death/hub recovery, manual tasks (Guild/Enchant/Reforge/Collect), or open GUIs
            if !login_started
                || manual_idle
                || has_active_task
                || death_recovering
                || matches!(
                    phase.as_str(),
                    "stopped"
                        | "stopping"
                        | "connecting"
                        | "reconnecting"
                        | "collecting"
                        | "guild_task"
                        | "enchanting"
                        | "reforging"
                        | "boss_farming"
                        | "dungeon"
                )
            {
                stationary_since = None;
                off_target_since = None;
                poll_secs = 3;
                continue;
            }

            if container_open {
                stationary_since = None;
                off_target_since = None;
                poll_secs = 2;
                continue;
            }

            let Some(acc) = acc_opt else {
                continue;
            };
            let settings = mgr.get_settings();
            bot.set_anti_knockback(settings.anti_knockback_enabled, 0.0, 0.0);
            let map = mgr.get_map_for_account(&acc);
            let pos = bot.position();

            // Immediate Hub guard: if bot is stuck/kicked in the main Hub (not warping), immediately re-enter /boxmining!
            if is_at_hub(pos) && !warping_busy && map.released {
                let cooldown_ok = last_recovery_at
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(14));
                if cooldown_ok {
                    stationary_since = None;
                    off_target_since = None;
                    last_recovery_at = Some(Instant::now());
                    let bot_clone = bot.clone();
                    let mgr_clone = Arc::clone(&mgr);
                    let rnr_clone = Arc::clone(&rnr);
                    rnr.spawn_flow_task(async move {
                        warp_to_selected_map_and_resume(
                            bot_clone,
                            mgr_clone,
                            rnr_clone,
                            session_id,
                            "Phát hiện bot đang kẹt ở Hub — tự động vào lại cụm /boxmining",
                        )
                        .await;
                    });
                }
                poll_secs = 2;
                continue;
            }

            if !map.released || map.mode == "lobby" {
                stationary_since = None;
                off_target_since = None;
                poll_secs = 5;
                continue;
            }

            let target_coord = effective_target_coord_for_phase(&acc, &map, &phase);
            let target = target_coord.to_vec3();
            let horiz = ((pos.x - target.x).powi(2) + (pos.z - target.z).powi(2)).sqrt();
            let dy = (pos.y - target.y).abs();

            // Tight drift threshold when standing at a work position (knockback/push recovery)
            let drift_tol = if phase == "mob_farming" {
                if settings.farm.auto_chase {
                    settings.farm.chase_range.max(settings.watchdog_max_distance)
                } else {
                    2.0
                }
            } else if phase == "nuker" && has_nuker_task {
                2.5
            } else if phase == "afk" {
                1.8
            } else {
                1.2
            };
            let dy_drift_tol = if phase == "nuker" && has_nuker_task {
                4.5
            } else if phase == "afk" {
                2.5
            } else {
                2.2
            };
            let within_drift_tol = horiz <= drift_tol && dy <= dy_drift_tol;
            let sudden_teleport = last_pos.is_some_and(|prev| prev.distance_to(pos) > 12.0);
            let on_wrong_map_sanh = map.id != "map1" && is_on_map1_spawn_platform(pos);
            let is_small_same_map_drift =
                horiz <= 18.0 && dy <= 8.0 && !sudden_teleport && !on_wrong_map_sanh;

            // Working-phase off-target recovery:
            // - Small knockback on the same map (<= 18m horiz, <= 8m Y, not a sudden teleport / Map 1 Sảnh):
            //   walk directly back to the exact coordinates without re-warping.
            // - Large displacement / sudden teleport / back at Map 1 Sảnh (e.g. right after Prestige!):
            //   NEVER walk on Map 1 — warp back to the selected map via /warps!
            if !warping_busy
                && phase != "navigating"
                && !within_drift_tol
                && matches!(
                    phase.as_str(),
                    "farming" | "nuker" | "afk" | "mob_farming" | "standing"
                )
            {
                let since_off = *off_target_since.get_or_insert_with(Instant::now);
                let drift_cd_ok = rnr
                    .inner
                    .lock()
                    .last_drift_walk_at
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(8));
                if is_small_same_map_drift {
                    if since_off.elapsed() >= Duration::from_secs(2) && drift_cd_ok {
                        off_target_since = None;
                        stationary_since = None;
                        let prev_phase = phase.clone();
                        {
                            let mut rt = rnr.inner.lock();
                            rt.last_drift_walk_at = Some(Instant::now());
                            if prev_phase == "farming" {
                                rt.autoclick_sent = false;
                                rt.watching_autoclick_chat = false;
                                if let Some(h) = rt.mine_tool_task.take() {
                                    h.abort();
                                }
                            }
                            rt.phase = "navigating".to_string();
                        }
                        mgr.emit_state();
                        mgr.log_acc(
                            &acc.id,
                            &acc.username,
                            "warn",
                            format!(
                                "📍 Bot bị lệch nhẹ khỏi tọa độ yêu cầu ({horiz:.2}m) — tự động đi lại tọa độ ({:.2}, {:.2}, {:.2})...",
                                target_coord.x, target_coord.y, target_coord.z
                            ),
                        );

                        let bot_clone = bot.clone();
                        let mgr_clone = Arc::clone(&mgr);
                        let rnr_clone = Arc::clone(&rnr);
                        let acc_clone = acc.clone();
                        let map_clone = map.clone();
                        rnr.spawn_flow_task(async move {
                            let arrived = if map_clone.mode == "afk"
                                && is_coord_near_water(&bot_clone, target_coord, 3)
                            {
                                navigate_to_water_target(
                                    &bot_clone,
                                    &mgr_clone,
                                    &rnr_clone,
                                    session_id,
                                    target_coord,
                                    0.9,
                                    &map_clone.name,
                                    false,
                                    false,
                                )
                                .await
                            } else {
                                navigate_to_coord(
                                    &bot_clone,
                                    &mgr_clone,
                                    &rnr_clone,
                                    session_id,
                                    target_coord,
                                    0.85,
                                    &map_clone.name,
                                )
                                .await
                            };
                            if !rnr_clone.is_session_valid(&bot_clone, session_id) {
                                return;
                            }
                            if arrived {
                                let cur = bot_clone.position();
                                let err = ((cur.x - target_coord.x).powi(2)
                                    + (cur.z - target_coord.z).powi(2))
                                .sqrt();
                                mgr_clone.log_acc(
                                    &acc_clone.id,
                                    &acc_clone.username,
                                    "success",
                                    format!(
                                        "📍 Đã quay lại đúng tọa độ ({:.2}, {:.2}, {:.2}) — lệch {err:.2}m!",
                                        target_coord.x, target_coord.y, target_coord.z
                                    ),
                                );
                                match prev_phase.as_str() {
                                    "farming" => {
                                        gui_autoclick_an_toan(&bot_clone, &mgr_clone, &rnr_clone, session_id).await;
                                    }
                                    "afk" | "nuker" | "mob_farming" | "standing" => {
                                        rnr_clone.set_phase(&prev_phase);
                                        mgr_clone.emit_state();
                                    }
                                    _ => {
                                        execute_map_operation(
                                            bot_clone,
                                            mgr_clone,
                                            rnr_clone,
                                            session_id,
                                            &acc_clone,
                                            &map_clone,
                                        )
                                        .await;
                                    }
                                }
                            } else {
                                // Failed to walk back (e.g., on wrong map or blocked) -> Warp selected map!
                                warp_to_selected_map_and_resume(
                                    bot_clone,
                                    mgr_clone,
                                    rnr_clone,
                                    session_id,
                                    "Không đi bộ quay lại tọa độ cũ được",
                                )
                                .await;
                            }
                        });
                        poll_secs = 2;
                        continue;
                    }
                } else if since_off.elapsed() >= Duration::from_secs(3) && drift_cd_ok {
                    off_target_since = None;
                    stationary_since = None;
                    last_recovery_at = Some(Instant::now());
                    rnr.inner.lock().last_drift_walk_at = Some(Instant::now());

                    let reason = if on_wrong_map_sanh {
                        "Phát hiện bot bị đưa về Map 1 / Sảnh (sau Prestige hoặc teleport)"
                    } else {
                        "Phát hiện bot bị dịch chuyển xa khỏi bãi đang chọn"
                    };
                    let bot_clone = bot.clone();
                    let mgr_clone = Arc::clone(&mgr);
                    let rnr_clone = Arc::clone(&rnr);
                    rnr.spawn_flow_task(async move {
                        warp_to_selected_map_and_resume(
                            bot_clone,
                            mgr_clone,
                            rnr_clone,
                            session_id,
                            reason,
                        )
                        .await;
                    });
                    poll_secs = 2;
                    continue;
                }
            } else {
                off_target_since = None;
            }

            let tol = settings.watchdog_max_distance.max(4.5);
            let at_target = horiz <= tol && dy <= 6.0;

            // Verify bot is ACTUALLY mining / farming / nuking / AFK — NOT standing idle in `online`
            // or stuck in `farming` with autoclick/mine_tool dead!
            let actively_working = match map.mode.as_str() {
                "mine" => {
                    if acc.farm_mode {
                        phase == "mob_farming" && has_killaura_task
                    } else if acc.nuker_mode {
                        has_nuker_task
                            && (phase == "nuker"
                                || (phase == "farming" && autoclick_sent && has_mine_tool_task))
                    } else {
                        phase == "farming" && autoclick_sent && has_mine_tool_task
                    }
                }
                "farm" => phase == "mob_farming" && has_killaura_task,
                "afk" => phase == "afk" && has_afk_task,
                "stand" => phase == "standing",
                _ => true,
            };

            let moved = last_pos.is_some_and(|prev| prev.distance_to(pos) > 0.35);
            last_pos = Some(pos);

            if (at_target && actively_working) || moved {
                stationary_since = None;
                poll_secs = if within_drift_tol && !warping_busy && actively_working {
                    4
                } else {
                    2
                };
                continue;
            }
            poll_secs = 2;

            // Standing still while NOT actively mining/working OR NOT at required coordinates!
            let since = *stationary_since.get_or_insert_with(Instant::now);
            let stuck_secs = since.elapsed().as_secs();
            let cooldown_ok = last_recovery_at
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(22));

            // 75s grace while navigating long distances / detours; 22s while warp sequence is mid-flight;
            // 10s when standing idle (not mining, not warping, not moving — even if at coordinates!).
            let threshold_secs = if phase == "navigating" {
                75
            } else if warping_busy {
                22
            } else {
                10
            };
            if stuck_secs >= threshold_secs && cooldown_ok {
                stationary_since = None;
                last_recovery_at = Some(Instant::now());

                let reason = if at_target && !actively_working {
                    "Phát hiện bot đứng im tại bãi nhưng chưa đào/không hoạt động"
                } else {
                    "Phát hiện bot đứng im (không đào, không warp, không di chuyển)"
                };

                let bot_clone = bot.clone();
                let mgr_clone = Arc::clone(&mgr);
                let rnr_clone = Arc::clone(&rnr);
                rnr.spawn_flow_task(async move {
                    warp_to_selected_map_and_resume(
                        bot_clone,
                        mgr_clone,
                        rnr_clone,
                        session_id,
                        reason,
                    )
                    .await;
                });
            }
        }
    });

    rt.watchdog_task = Some(handle);
}

/// Runs the required operation at the current map position (Farm Mob / Nuker / Mine Autoclick / Online).
async fn execute_map_operation(
    bot: Client,
    manager: Arc<BotManager>,
    runner: Arc<AccountRunner>,
    session_id: u64,
    acc: &AccountConfig,
    map_cfg: &MapConfig,
) {
    if !runner.is_session_valid(&bot, session_id) {
        return;
    }
    if map_cfg.mode == "lobby" {
        stop_pathfinding_clean(&bot).await;
        runner.set_phase("online");
        manager.emit_state();
        start_anti_afk(bot, manager, runner, session_id);
        return;
    }
    if map_cfg.mode == "stand" {
        stop_pathfinding_clean(&bot).await;
        runner.set_phase("standing");
        let p = bot.position();
        manager.log_acc(
            &acc.id,
            &acc.username,
            "success",
            format!(
                "🧍 Đã đến vị trí map [{}] ({:.2}, {:.1}, {:.2}) — bot đứng im tại vị trí này.",
                map_cfg.name, p.x, p.y, p.z
            ),
        );
        manager.emit_state();
        start_anti_afk(bot, manager, runner, session_id);
        return;
    }
    let latest_acc = manager.get_account(&acc.id);
    let want_mob_farm = map_cfg.mode == "farm"
        || latest_acc.as_ref().is_some_and(|a| a.farm_mode);
    if want_mob_farm {
        start_farm_killaura(bot.clone(), Arc::clone(&manager), Arc::clone(&runner), session_id);
    } else if map_cfg.mode == "mine" {
        let want_nuker = latest_acc.as_ref().is_some_and(|a| a.nuker_mode);
        if want_nuker {
            start_mine_nuker(
                bot.clone(),
                Arc::clone(&manager),
                Arc::clone(&runner),
                session_id,
                None,
            );
        } else {
            gui_autoclick_an_toan(&bot, &manager, &runner, session_id).await;
        }
    } else {
        runner.set_phase("online");
        manager.emit_state();
    }
    start_anti_afk(bot, manager, runner, session_id);
}

/// Waits for `bot.logged_in()` to return `true` across Velocity/BungeeCord sub-server
/// transfers (`InConfigState` temporarily removes `InstanceName`), returning `false` only
/// if the account is shutting down, disconnected (`session_id` changed), or timed out.
async fn wait_until_logged_in(
    bot: &Client,
    runner: &AccountRunner,
    session_id: u64,
    timeout: Duration,
) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if runner.is_shutting_down() || runner.inner.lock().session_id != session_id {
            return false;
        }
        if bot.logged_in() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        sleep(Duration::from_millis(250)).await;
    }
}

/// Unified death recovery flow:
/// 1. Deduplicates multiple death signals (`Event::Death`, `PlayerCombatKill`, `SetHealth <= 0`).
/// 2. Stops active tasks/movement and boosts ECS tick rate for immediate packet processing.
/// 3. Sends `PerformRespawn` and retries until confirmed alive (`!Dead` and `Health > 0`).
/// 4. Sends `/hub` to return to lobby and waits cleanly across sub-server transfer.
/// 5. Runs `vao_dao_with_opts(..., true)` (`/boxmining` -> `/warps` -> walk to target position).
fn trigger_death_recovery(
    bot: Client,
    manager: Arc<BotManager>,
    runner: Arc<AccountRunner>,
    username: String,
) {
    if runner.is_shutting_down() {
        return;
    }

    // Inside Dungeon (`minecraft:dungeon_world`), LuckyVN auto-respawns players at the Checkpoint after 5s!
    // NEVER abort the Dungeon task or send `/hub` when dying inside Dungeon!
    let in_dungeon = {
        let rt = runner.inner.lock();
        rt.phase == "dungeon" || rt.dungeon_map.is_some()
    } || is_in_dungeon_dimension(&bot);
    if in_dungeon {
        let (should_log, sid) = {
            let mut rt = runner.inner.lock();
            let ok = rt
                .last_death_recovery_at
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(5));
            if ok {
                rt.last_death_recovery_at = Some(Instant::now());
            }
            (ok, rt.session_id)
        };
        if should_log {
            manager.log_acc(
                &runner.account_id,
                &username,
                "warn",
                "💀 Bot bị hạ trong Dungeon — chờ server hồi sinh tại Checkpoint (5s) để tự đi tiếp ải hiện tại!",
            );
            let bot_c = bot.clone();
            let rnr_c = Arc::clone(&runner);
            tokio::spawn(async move {
                sleep(Duration::from_millis(1100)).await;
                if !rnr_c.is_session_valid(&bot_c, sid) {
                    return;
                }
                let still_dead = bot_c.get_component::<Dead>().is_some()
                    || bot_c.get_component::<Health>().is_some_and(|h| *h <= 0.0);
                if still_dead {
                    bot_c.write_packet(ServerboundClientCommand {
                        action: ClientCommandAction::PerformRespawn,
                    });
                }
            });
        }
        return;
    }

    let (should_recover, sid, resume_boss_state) = {
        let mut rt = runner.inner.lock();
        let ok = rt
            .last_death_recovery_at
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(12));
        let boss_state_saved = if rt.boss_farm_map.is_some() || !rt.boss_farm_queue.is_empty() {
            Some((rt.boss_farm_map.clone(), rt.boss_farm_queue.clone()))
        } else {
            None
        };
        if ok {
            let now = Instant::now();
            rt.last_death_recovery_at = Some(now);
            rt.last_hub_recovery_at = Some(now);
            rt.dang_thuc_thi_vao_dao = false;
            rt.autoclick_sent = false;
            rt.watching_autoclick_chat = false;
            rt.warp_selected = false;
            rt.waiting_for_warp_menu = false;
            rt.phase = "warping".to_string();
            if let Some(h) = rt.killaura_task.take() {
                h.abort();
            }
            if let Some(h) = rt.nuker_task.take() {
                h.abort();
            }
            if let Some(h) = rt.mine_tool_task.take() {
                h.abort();
            }
            if let Some(h) = rt.afk_task.take() {
                h.abort();
            }
            if let Some(h) = rt.active_task_handle.take() {
                h.abort();
            }
            rt.afk_entered_at = None;
        }
        (ok, rt.session_id, boss_state_saved)
    };

    if !should_recover {
        return;
    }

    runner.cancel_nav();
    apply_bot_power_profile(&bot, &runner, 30, 20, 6);
    manager.emit_state();
    manager.log_acc(
        &runner.account_id,
        &username,
        "warn",
        "💀 Bot bị giết! Tự động hồi sinh -> /hub về sảnh -> /boxmining vào cụm -> đi tới vị trí yêu cầu...",
    );

    let acc_id_c = runner.account_id.clone();
    tokio::spawn(async move {
        disable_sprint(&bot);
        bot.ecs
            .lock()
            .write_message(StopMiningBlockEvent { entity: bot.entity });
        stop_pathfinding_clean(&bot).await;

        sleep(Duration::from_millis(600)).await;
        if !wait_until_logged_in(&bot, &runner, sid, Duration::from_secs(10)).await {
            return;
        }

        // Step 1: Respawn in-place and confirm the bot is alive before running /hub
        let mut revived = false;
        for attempt in 0..4u8 {
            let is_dead = bot.get_component::<Dead>().is_some()
                || bot.get_component::<Health>().is_some_and(|h| *h <= 0.0);
            if !is_dead && attempt > 0 {
                revived = true;
                break;
            }
            if is_dead || attempt == 0 {
                bot.write_packet(ServerboundClientCommand {
                    action: ClientCommandAction::PerformRespawn,
                });
            }

            let wait_deadline = Instant::now() + Duration::from_millis(1200);
            while Instant::now() < wait_deadline {
                sleep(Duration::from_millis(200)).await;
                if runner.is_shutting_down() || runner.inner.lock().session_id != sid {
                    return;
                }
                let still_dead = bot.get_component::<Dead>().is_some()
                    || bot.get_component::<Health>().is_some_and(|h| *h <= 0.0);
                if bot.logged_in() && !still_dead {
                    revived = true;
                    break;
                }
            }
            if revived {
                break;
            }
        }

        if revived {
            manager.log_acc(
                &acc_id_c,
                &username,
                "success",
                "❤️ Bot đã hồi sinh thành công! Đang gửi /hub để về sảnh...",
            );
        }

        sleep(Duration::from_millis(1000)).await;
        if !wait_until_logged_in(&bot, &runner, sid, Duration::from_secs(12)).await {
            return;
        }

        // Step 2: Send /hub to return to lobby (refresh hub cooldown so server's transfer chat
        // does not trigger duplicate sub-server kick recovery)
        runner.inner.lock().last_hub_recovery_at = Some(Instant::now());
        bot.chat("/hub");
        manager.log_acc(
            &acc_id_c,
            &username,
            "system",
            "🏠 Đã gửi /hub về sảnh — chờ chuyển sảnh xong rồi vào lại cụm /boxmining...",
        );

        sleep(Duration::from_millis(3500)).await;
        if !wait_until_logged_in(&bot, &runner, sid, Duration::from_secs(15)).await {
            return;
        }
        sleep(Duration::from_millis(1500)).await;
        if !wait_until_logged_in(&bot, &runner, sid, Duration::from_secs(10)).await {
            return;
        }

        // Step 3: Enter /boxmining cluster -> if previously Boss Farming, automatically resume Boss Farm;
        // otherwise open /warps and walk to the map's configured position.
        {
            let mut rt = runner.inner.lock();
            if rt.session_id == sid {
                rt.dang_thuc_thi_vao_dao = false;
            }
        }
        if let Some((boss_id_opt, boss_queue)) = resume_boss_state
            && let Some((routes, start_idx)) =
                resolve_saved_boss_farm_state(boss_id_opt.as_deref(), &boss_queue)
        {
            let lobby_cmd = {
                let s = manager.get_settings().lobby_command;
                if s.trim().is_empty() {
                    "/boxmining".to_string()
                } else {
                    s
                }
            };
            bot.chat(lobby_cmd);
            sleep(Duration::from_secs(6)).await;
            if wait_until_logged_in(&bot, &runner, sid, Duration::from_secs(15)).await {
                spawn_boss_farm_task(bot, manager, runner, sid, routes, start_idx);
            }
            return;
        }
        vao_dao_with_opts(bot, manager, runner, sid, true).await;
    });
}

/// Waits reactively for a server teleport (position change > 3.5m) AND waits only until
/// the standing chunk has loaded (typically 200-600ms), avoiding multi-second blind sleeps!
async fn wait_for_teleport_and_world_ready(
    bot: &Client,
    runner: &AccountRunner,
    session_id: u64,
    pos_before: Vec3,
    max_wait: Duration,
) -> bool {
    let start = Instant::now();
    let mut teleported = false;
    while start.elapsed() < max_wait {
        if !runner.is_session_valid(bot, session_id) {
            return false;
        }
        let pos = bot.position();
        if !teleported && pos.distance_to(pos_before) > 3.5 {
            teleported = true;
        }
        if teleported {
            let bp = BlockPos::new(
                pos.x.floor() as i32,
                pos.y.floor() as i32,
                pos.z.floor() as i32,
            );
            if is_chunk_loaded_at(bot, bp) {
                sleep(Duration::from_millis(180)).await;
                return true;
            }
        }
        sleep(Duration::from_millis(80)).await;
    }
    teleported
}

/// Runs `/daily` + `/stats`/`/mastery`/`/prestige` once per session in the background AFTER
/// the bot has already warped and reached its destination (never delaying warp/movement!).
fn schedule_startup_daily_and_stats_once(
    bot: Client,
    manager: Arc<BotManager>,
    runner: Arc<AccountRunner>,
    session_id: u64,
) {
    let should_spawn = {
        let mut rt = runner.inner.lock();
        if rt.session_id != session_id || rt.startup_daily_scheduled {
            false
        } else {
            rt.startup_daily_scheduled = true;
            true
        }
    };
    if !should_spawn {
        return;
    }
    tokio::spawn(async move {
        // Wait until bot is settled at its mine/AFK/lobby destination (not warping/navigating/nuking)
        let deadline = Instant::now() + Duration::from_secs(90);
        while Instant::now() < deadline {
            sleep(Duration::from_secs(2)).await;
            if !runner.is_session_valid(&bot, session_id) {
                return;
            }
            let ready = {
                let rt = runner.inner.lock();
                !rt.dang_thuc_thi_vao_dao
                    && rt.active_task_handle.is_none()
                    && rt.nuker_task.is_none()
                    && matches!(
                        rt.phase.as_str(),
                        "farming" | "afk" | "online" | "mob_farming" | "standing"
                    )
            };
            let gui_open = bot
                .get_component::<Inventory>()
                .is_some_and(|inv| inv.id != 0);
            if ready && !gui_open {
                break;
            }
        }
        if !runner.is_session_valid(&bot, session_id) {
            return;
        }
        let still_safe = {
            let rt = runner.inner.lock();
            !rt.dang_thuc_thi_vao_dao && rt.active_task_handle.is_none()
        };
        if !still_safe {
            return;
        }
        nhan_qua_daily(&bot, &manager, &runner, session_id).await;
        if !runner.is_session_valid(&bot, session_id) {
            return;
        }
        scan_account_stats_and_prestige(&bot, &manager, &runner, session_id).await;
    });
}

async fn vao_dao_with_opts(
    bot: Client,
    manager: Arc<BotManager>,
    runner: Arc<AccountRunner>,
    session_id: u64,
    force_rewarp: bool,
) {
    let Some(acc) = manager.get_account(&runner.account_id) else {
        return;
    };
    let settings = manager.get_settings();
    let map = manager.get_map_for_account(&acc);

    if !map.released {
        manager.log_acc(
            &acc.id,
            &acc.username,
            "warn",
            format!("{} chưa ra mắt — hủy lệnh /warps.", map.name),
        );
        return;
    }

    {
        let mut rt = runner.inner.lock();
        if runner.is_shutting_down()
            || !bot.logged_in()
            || rt.dang_thuc_thi_vao_dao
            || rt.session_id != session_id
        {
            return;
        }
        rt.dang_thuc_thi_vao_dao = true;
        rt.manual_idle = false;
        rt.phase = "warping".to_string();
        rt.warp_selected = false;
        rt.waiting_for_warp_menu = false;
        rt.autoclick_sent = false;
        rt.thoi_gian_autoclick_cuoi = Instant::now();
    }
    manager.emit_state();

    manager.log_acc(
        &acc.id,
        &acc.username,
        "system",
        format!("[MAP MODE] Dang chay che do: {}", map.name.to_uppercase()),
    );

    // Smart no-rewarp: if bot is ALREADY at/near the target coordinates (and not forced to re-warp),
    // skip /boxmining & /warps completely — just switch operation or walk to the nearby coordinates!
    if !force_rewarp {
        if map.mode == "lobby" {
            start_auto_hoisuc_loop(bot.clone(), Arc::clone(&manager), Arc::clone(&runner), session_id);
            start_auto_pv_deposit_loop(bot.clone(), Arc::clone(&manager), Arc::clone(&runner), session_id);
            if acc.auto_prestige {
                start_auto_prestige_loop(bot.clone(), Arc::clone(&manager), Arc::clone(&runner), session_id);
            }
            if is_at_sanh(bot.position()) {
                stop_pathfinding_clean(&bot).await;
                {
                    let mut rt = runner.inner.lock();
                    if rt.session_id == session_id {
                        rt.dang_thuc_thi_vao_dao = false;
                        rt.warp_selected = true;
                        rt.phase = "online".to_string();
                    }
                }
                manager.log_acc(
                    &acc.id,
                    &acc.username,
                    "success",
                    "Đã ở Sảnh (0.490, 201, 0.523) — bot đứng yên tại Sảnh.",
                );
                manager.emit_state();
                start_anti_afk(bot, manager, runner, session_id);
                return;
            }
            // If already in BoxMining (on another map), use /spawn to return to Sảnh (0.5, 201, 0.5)
            let spawn_ok = return_to_sanh_via_spawn(
                &bot,
                &manager,
                &runner,
                session_id,
                &acc.id,
                &acc.username,
                "Sảnh",
            )
            .await;
            if spawn_ok {
                stop_pathfinding_clean(&bot).await;
                {
                    let mut rt = runner.inner.lock();
                    if rt.session_id == session_id {
                        rt.dang_thuc_thi_vao_dao = false;
                        rt.warp_selected = true;
                        rt.phase = "online".to_string();
                    }
                }
                manager.emit_state();
                start_anti_afk(bot, manager, runner, session_id);
                return;
            }
        }

        if map.mode == "afk"
            && bot.position().distance_to(map.mine_position.to_vec3()) < 300.0
        {
            start_auto_hoisuc_loop(bot.clone(), Arc::clone(&manager), Arc::clone(&runner), session_id);
            start_auto_pv_deposit_loop(bot.clone(), Arc::clone(&manager), Arc::clone(&runner), session_id);
            di_vao_khu_afk(&bot, &manager, &runner, session_id, &map).await;
            {
                let mut rt = runner.inner.lock();
                if rt.session_id == session_id {
                    rt.dang_thuc_thi_vao_dao = false;
                }
            }
            manager.emit_state();
            return;
        }

        if map.mode != "afk" && map.mode != "lobby" {
            let pos = bot.position();
            let target = effective_target_coord(&acc, &map).to_vec3();
            let horiz = ((pos.x - target.x).powi(2) + (pos.z - target.z).powi(2)).sqrt();
            let dy = (pos.y - target.y).abs();

            if horiz <= 0.85 && dy <= 1.8 {
                start_auto_hoisuc_loop(bot.clone(), Arc::clone(&manager), Arc::clone(&runner), session_id);
                start_auto_pv_deposit_loop(bot.clone(), Arc::clone(&manager), Arc::clone(&runner), session_id);
                if acc.auto_prestige {
                    start_auto_prestige_loop(bot.clone(), Arc::clone(&manager), Arc::clone(&runner), session_id);
                }
                {
                    let mut rt = runner.inner.lock();
                    if rt.session_id == session_id {
                        rt.dang_thuc_thi_vao_dao = false;
                        rt.warp_selected = true;
                    }
                }
                execute_map_operation(bot, manager, runner, session_id, &acc, &map).await;
                return;
            } else if horiz < 25.0 && dy < 10.0 && !(map.id != "map1" && is_at_sanh(pos)) {
                start_auto_hoisuc_loop(bot.clone(), Arc::clone(&manager), Arc::clone(&runner), session_id);
                start_auto_pv_deposit_loop(bot.clone(), Arc::clone(&manager), Arc::clone(&runner), session_id);
                if acc.auto_prestige {
                    start_auto_prestige_loop(bot.clone(), Arc::clone(&manager), Arc::clone(&runner), session_id);
                }
                let arrived = di_den_vi_tri_dao(&bot, &manager, &runner, session_id).await;
                {
                    let mut rt = runner.inner.lock();
                    if rt.session_id == session_id {
                        rt.dang_thuc_thi_vao_dao = false;
                        rt.warp_selected = true;
                    }
                }
                if arrived && runner.is_session_valid(&bot, session_id) {
                    execute_map_operation(bot, manager, runner, session_id, &acc, &map).await;
                } else {
                    manager.emit_state();
                }
                return;
            }
        }
    }

    sleep(Duration::from_millis(300)).await;
    if !wait_until_logged_in(&bot, &runner, session_id, Duration::from_secs(15)).await {
        let mut rt = runner.inner.lock();
        if rt.session_id == session_id {
            rt.dang_thuc_thi_vao_dao = false;
            rt.phase = "online".to_string();
        }
        drop(rt);
        manager.emit_state();
        return;
    }

    // Strictly verify the bot actually entered BoxMining cluster (NOT stuck in main Hub!)
    let entered_cluster =
        ensure_in_boxmining_cluster(&bot, &manager, &runner, session_id, true).await;
    if !entered_cluster || !runner.is_session_valid(&bot, session_id) {
        let mut rt = runner.inner.lock();
        if rt.session_id == session_id {
            rt.dang_thuc_thi_vao_dao = false;
            rt.waiting_for_warp_menu = false;
            rt.phase = "online".to_string();
        }
        drop(rt);
        manager.emit_state();
        return;
    }

    // Schedule /daily and /stats scan in the background AFTER arriving at destination
    // so the bot immediately opens /warps and walks to the mine without standing still!
    schedule_startup_daily_and_stats_once(
        bot.clone(),
        Arc::clone(&manager),
        Arc::clone(&runner),
        session_id,
    );

    start_auto_hoisuc_loop(bot.clone(), Arc::clone(&manager), Arc::clone(&runner), session_id);
    start_auto_pv_deposit_loop(bot.clone(), Arc::clone(&manager), Arc::clone(&runner), session_id);

    if acc.auto_prestige {
        start_auto_prestige_loop(bot.clone(), Arc::clone(&manager), Arc::clone(&runner), session_id);
    }

    if map.mode == "lobby" {
        if !is_at_sanh(bot.position()) {
            let _ = return_to_sanh_via_spawn(
                &bot,
                &manager,
                &runner,
                session_id,
                &acc.id,
                &acc.username,
                "Sảnh",
            )
            .await;
        }
        stop_pathfinding_clean(&bot).await;
        {
            let mut rt = runner.inner.lock();
            if rt.session_id == session_id {
                rt.dang_thuc_thi_vao_dao = false;
                rt.warp_selected = true;
                rt.phase = "online".to_string();
            }
        }
        let p = bot.position();
        manager.log_acc(
            &acc.id,
            &acc.username,
            "success",
            format!(
                "Đã vào cụm BoxMining — đứng yên tại Sảnh ({:.3}, {:.0}, {:.3}).",
                p.x, p.y, p.z
            ),
        );
        manager.emit_state();
        start_anti_afk(bot, manager, runner, session_id);
        return;
    }

    if map.mode == "afk" {
        di_vao_khu_afk(&bot, &manager, &runner, session_id, &map).await;
        {
            let mut rt = runner.inner.lock();
            if rt.session_id == session_id {
                rt.dang_thuc_thi_vao_dao = false;
            }
        }
        manager.emit_state();
        return;
    }

    let warp_cmd = if settings.warp_command.trim().is_empty() {
        "/warps".to_string()
    } else {
        settings.warp_command.clone()
    };

    for attempt in 1..=3u8 {
        if !runner.is_session_valid(&bot, session_id) {
            return;
        }
        if is_at_hub(bot.position()) {
            let ok = ensure_in_boxmining_cluster(&bot, &manager, &runner, session_id, true).await;
            if !ok {
                break;
            }
        }
        {
            let mut rt = runner.inner.lock();
            if rt.session_id != session_id {
                return;
            }
            rt.waiting_for_warp_menu = true;
            rt.warp_selected = false;
        }
        manager.emit_state();
        bot.chat(warp_cmd.clone());
        manager.log_acc(
            &acc.id,
            &acc.username,
            "system",
            if attempt == 1 {
                format!("Dang mo menu warp bang lenh: {warp_cmd}")
            } else {
                format!("🔄 Thử mở lại menu warp: {warp_cmd} (lần {attempt}/3)...")
            },
        );

        let wait_until = Instant::now() + Duration::from_millis(4200);
        while Instant::now() < wait_until {
            if !runner.is_session_valid(&bot, session_id) {
                return;
            }
            if runner.inner.lock().warp_selected {
                // Event::Packet(OpenScreen) now owns teleport -> navigate -> execute_map_operation
                return;
            }
            sleep(Duration::from_millis(150)).await;
        }
    }

    {
        let mut rt = runner.inner.lock();
        if rt.session_id == session_id {
            rt.dang_thuc_thi_vao_dao = false;
            rt.waiting_for_warp_menu = false;
            rt.phase = "online".to_string();
        }
    }
    manager.emit_state();
}

/// Normalize Minecraft Unicode small-caps / fullwidth stylized letters into plain
/// lowercase ASCII/Vietnamese letters so LuckyVN Scoreboard & GUI tooltips match reliably.
fn normalize_mc_font(raw: &str) -> String {
    let stripped = strip_mc_colors(raw);
    let mut out = String::with_capacity(stripped.len());
    for ch in stripped.chars() {
        let mapped = match ch {
            'ᴀ' => 'a',
            'ʙ' => 'b',
            'ᴄ' => 'c',
            'ᴅ' => 'd',
            'ᴆ' => 'đ',
            'ᴇ' => 'e',
            'ꜰ' => 'f',
            'ɢ' => 'g',
            'ʜ' => 'h',
            'ɪ' => 'i',
            'ᴊ' => 'j',
            'ᴋ' => 'k',
            'ʟ' => 'l',
            'ᴍ' => 'm',
            'ɴ' => 'n',
            'ᴏ' => 'o',
            'ᴘ' => 'p',
            'ǫ' | 'ꞯ' => 'q',
            'ʀ' => 'r',
            'ꜱ' => 's',
            'ᴛ' => 't',
            'ᴜ' => 'u',
            'ᴠ' => 'v',
            'ᴡ' => 'w',
            'ʏ' => 'y',
            'ᴢ' => 'z',
            '\u{FF01}'..='\u{FF5E}' => {
                char::from_u32((ch as u32) - 0xFF01 + 0x21).unwrap_or(ch)
            }
            _ => ch,
        };
        out.push(mapped);
    }
    out
}

/// Extracts `(donor_player_name, exact_phrase_to_chat)` from LuckyVN top-up fast-type events like:
/// `SỰ KIỆN CHAT! Khen CauBa0 bằng cách gõ nhanh: CauBa0 đẹp trai nhất server - 5 người nhanh nhất nhận 10 Points!`
/// Strictly rejects player-forged chat lines (any `:`/`<`/`>`/alphanumeric before `SỰ KIỆN CHAT!`)
/// and rejects any extracted text beginning with `/` or `.`.
fn extract_luckyvn_chat_event(raw_text: &str) -> Option<(Option<String>, String)> {
    let clean = strip_mc_colors(raw_text);
    if clean.is_empty() {
        return None;
    }

    // Build char-indexed map: (orig_byte_start, orig_char, normalized_lowercase_char)
    let mut chars: Vec<(usize, char, char)> = Vec::with_capacity(clean.len());
    for (byte_idx, ch) in clean.char_indices() {
        let mapped = normalize_mc_font(&ch.to_string());
        let norm_ch = mapped
            .chars()
            .next()
            .and_then(|c| c.to_lowercase().next())
            .unwrap_or(ch);
        chars.push((byte_idx, ch, norm_ch));
    }
    let norm_chars: Vec<char> = chars.iter().map(|c| c.2).collect();

    let find_subslice = |hay: &[char], needle: &str, start: usize| -> Option<usize> {
        let n: Vec<char> = needle.chars().collect();
        if n.is_empty() || start + n.len() > hay.len() {
            return None;
        }
        hay[start..]
            .windows(n.len())
            .position(|w| w == n.as_slice())
            .map(|p| start + p)
    };

    let slice_orig = |start_ci: usize, end_ci: usize| -> &str {
        if start_ci >= end_ci || start_ci >= chars.len() {
            return "";
        }
        let b_start = chars[start_ci].0;
        let b_end = if end_ci >= chars.len() {
            clean.len()
        } else {
            chars[end_ci].0
        };
        &clean[b_start..b_end]
    };

    // 1. Must start with server announcement `SỰ KIỆN CHAT` (reject player chat prefixes!)
    let ev_pos = find_subslice(&norm_chars, "sự kiện chat", 0)
        .or_else(|| find_subslice(&norm_chars, "su kien chat", 0))?;
    if ev_pos > 8 {
        return None;
    }
    let prefix = slice_orig(0, ev_pos);
    if prefix
        .chars()
        .any(|c| c.is_alphanumeric() || matches!(c, ':' | '<' | '>' | '»'))
    {
        return None;
    }

    // 2. Locate fast-type marker (`gõ nhanh`, `go nhanh`, `nhập nhanh`, `chat nhanh`)
    let mut marker_found: Option<(usize, usize)> = None;
    for marker in [
        "gõ nhanh",
        "go nhanh",
        "nhập nhanh",
        "nhap nhanh",
        "chat nhanh",
    ] {
        if let Some(pos) = find_subslice(&norm_chars, marker, ev_pos) {
            let mlen = marker.chars().count();
            marker_found = Some((pos, pos + mlen));
            break;
        }
    }
    let (marker_start, marker_end) = marker_found?;

    // 3. Extract donor player name between `SỰ KIỆN CHAT` and `gõ nhanh`
    let mid_orig = slice_orig(ev_pos, marker_start);
    let mid_norm: String = norm_chars[ev_pos..marker_start].iter().collect();
    let mut donor_name: Option<String> = None;
    for kw in [
        "khen ",
        "cảm ơn ",
        "cam on ",
        "chúc mừng ",
        "chuc mung ",
        "ủng hộ ",
        "ung ho ",
    ] {
        if let Some(kw_idx) = mid_norm.find(kw) {
            let kw_char_end = mid_norm[..kw_idx + kw.len()].chars().count();
            let after_kw: String = mid_orig.chars().skip(kw_char_end).collect();
            if let Some(tok) = after_kw.split_whitespace().next() {
                let candidate =
                    tok.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_');
                if (3..=16).contains(&candidate.len())
                    && candidate
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_')
                {
                    donor_name = Some(candidate.to_string());
                    break;
                }
            }
        }
    }

    // 4. Advance past optional spaces and ':' after `gõ nhanh`
    let mut phrase_start = marker_end;
    while phrase_start < chars.len() && chars[phrase_start].1.is_whitespace() {
        phrase_start += 1;
    }
    if phrase_start < chars.len() && chars[phrase_start].1 == ':' {
        phrase_start += 1;
    }
    while phrase_start < chars.len() && chars[phrase_start].1.is_whitespace() {
        phrase_start += 1;
    }
    if phrase_start >= chars.len() {
        return None;
    }

    let raw_after = slice_orig(phrase_start, chars.len()).trim();
    if raw_after.is_empty() {
        return None;
    }

    // Confirm this really is a reward/praise fast-type announcement
    let after_norm = normalize_mc_font(raw_after).to_lowercase();
    let has_reward_hint = after_norm.contains("nhanh nhất")
        || after_norm.contains("nhanh nhat")
        || after_norm.contains("point")
        || after_norm.contains("nhận")
        || after_norm.contains("nhan");
    if !has_reward_hint && donor_name.is_none() {
        return None;
    }

    // 5. Strip trailing reward suffix (e.g. ` - 5 người nhanh nhất nhận 10 Points!`)
    // Scan right-to-left so phrases containing `-` remain intact.
    let mut phrase_slice = raw_after;
    let mut cut_done = false;
    for sep in [" - ", " – ", " — ", " | ", " (", " -", " –", " —"] {
        for (idx, _) in raw_after.rmatch_indices(sep) {
            let rhs = normalize_mc_font(&raw_after[idx + sep.len()..]).to_lowercase();
            let rhs_is_reward = rhs.contains("nhanh nhất")
                || rhs.contains("nhanh nhat")
                || ((rhs.contains("nhận") || rhs.contains("nhan"))
                    && (rhs.contains("point")
                        || rhs.contains("xu")
                        || rhs.contains("người")
                        || rhs.contains("nguoi")
                        || rhs.contains("thưởng")
                        || rhs.contains("thuong")));
            if rhs_is_reward {
                phrase_slice = &raw_after[..idx];
                cut_done = true;
                break;
            }
        }
        if cut_done {
            break;
        }
    }

    let phrase = phrase_slice
        .trim()
        .trim_matches(|c| matches!(c, '"' | '\'' | '«' | '»' | '`'))
        .trim()
        .to_string();

    if phrase.is_empty() || phrase.chars().count() > 120 {
        return None;
    }
    // Never execute slash/dot commands via chat event
    if phrase.starts_with('/') || phrase.starts_with('.') {
        return None;
    }

    Some((donor_name, phrase))
}

fn parse_roman_numeral(s: &str) -> Option<u32> {
    let up = s.trim().to_ascii_uppercase();
    if up.is_empty() || up.len() > 12 {
        return None;
    }
    let val = |c: char| -> Option<u32> {
        match c {
            'I' => Some(1),
            'V' => Some(5),
            'X' => Some(10),
            'L' => Some(50),
            'C' => Some(100),
            'D' => Some(500),
            'M' => Some(1000),
            _ => None,
        }
    };
    let chars: Vec<char> = up.chars().collect();
    let mut total: u32 = 0;
    for i in 0..chars.len() {
        let cur = val(chars[i])?;
        let next = chars.get(i + 1).and_then(|&c| val(c)).unwrap_or(0);
        if cur < next {
            total = total.checked_sub(cur).unwrap_or(0);
        } else {
            total = total.checked_add(cur)?;
        }
    }
    if total > 0 { Some(total) } else { None }
}

fn parse_money_amount(raw: &str) -> Option<f64> {
    let s = normalize_mc_font(raw)
        .replace([',', '$', ' '], "")
        .to_ascii_lowercase();
    if s.is_empty() {
        return None;
    }
    let (num_part, mult) = if let Some(p) = s.strip_suffix('t') {
        (p, 1e12)
    } else if let Some(p) = s.strip_suffix('b') {
        (p, 1e9)
    } else if let Some(p) = s.strip_suffix('m') {
        (p, 1e6)
    } else if let Some(p) = s.strip_suffix('k') {
        (p, 1e3)
    } else {
        (s.as_str(), 1.0)
    };
    num_part.parse::<f64>().ok().map(|v| v * mult)
}

fn extract_money_from_lines(lines: &[String]) -> Option<String> {
    for (idx, line) in lines.iter().enumerate() {
        let plain = normalize_mc_font(line);
        let plain_trimmed = plain.trim();
        let low = plain_trimmed.to_ascii_lowercase();
        if low.contains("requirement") || low.contains("yêu cầu") {
            continue;
        }
        if let Some(pos) = low
            .find("money")
            .or_else(|| low.find("tiền"))
            .or_else(|| low.find("balance"))
        {
            let kw_len = if low[pos..].starts_with("money") {
                5
            } else if low[pos..].starts_with("balance") {
                7
            } else {
                "tiền".len()
            };
            let after = plain_trimmed[pos + kw_len..]
                .trim_start_matches(|c: char| matches!(c, ':' | '-' | '|' | ' ' | '»' | '•' | '='));
            if after.chars().any(|c| c.is_ascii_digit()) {
                return Some(after.trim().to_string());
            }
            // Value might be on the next lore line
            if let Some(next) = lines.get(idx + 1) {
                let next_norm = normalize_mc_font(next);
                let next_trimmed = next_norm.trim();
                if next_trimmed.chars().any(|c| c.is_ascii_digit()) {
                    return Some(next_trimmed.to_string());
                }
            }
        }
    }
    None
}

fn collect_stack_text_lines(stack: &ItemStack) -> Vec<String> {
    let mut lines = Vec::new();
    if stack.is_empty() {
        return lines;
    }
    if let Some(cn) = stack.get_component::<CustomName>() {
        let s = strip_mc_colors(&cn.name.to_string());
        if !s.is_empty() {
            lines.push(s);
        }
    } else if let Some(iname) = stack.get_component::<ItemName>() {
        let s = strip_mc_colors(&iname.name.to_string());
        if !s.is_empty() {
            lines.push(s);
        }
    }
    if let Some(lore) = stack.get_component::<Lore>() {
        for l in &lore.lines {
            let s = strip_mc_colors(&l.to_string());
            if !s.is_empty() {
                lines.push(s);
            }
        }
    }
    lines
}

async fn open_command_gui_raw(
    bot: &Client,
    runner: &Arc<AccountRunner>,
    session_id: u64,
    cmd: &str,
    wait_ms: u64,
) -> Option<i32> {
    let h = bot.get_inventory();
    if h.id() != 0 {
        h.close();
        sleep(Duration::from_millis(250)).await;
    }
    if !runner.is_session_valid(bot, session_id) {
        return None;
    }
    bot.ecs
        .lock()
        .entity_mut(bot.entity)
        .insert(WaitingForInventoryOpen);
    bot.chat(cmd.to_string());

    let deadline = Instant::now() + Duration::from_millis(wait_ms);
    while Instant::now() < deadline {
        sleep(Duration::from_millis(100)).await;
        if !runner.is_session_valid(bot, session_id) {
            return None;
        }
        let still_waiting = bot
            .ecs
            .lock()
            .get::<WaitingForInventoryOpen>(bot.entity)
            .is_some();
        if let Some(inv) = bot.get_component::<Inventory>()
            && !still_waiting
            && inv.id != 0
            && inv.container_menu.is_some()
        {
            return Some(inv.id);
        }
    }
    None
}

fn current_bot_level(_bot: &Client, runner: &Arc<AccountRunner>) -> u32 {
    let (live_xp, sb_lv) = {
        let rt = runner.inner.lock();
        (rt.live_xp_level, rt.scoreboard_level)
    };
    live_xp
        .filter(|&l| l > 0)
        .or(sb_lv)
        .or(live_xp)
        .unwrap_or(0)
}

fn parse_scoreboard_line_into_rt(raw: &str, rt: &mut AccountRuntimeInner) -> bool {
    let norm = normalize_mc_font(raw);
    let trimmed = norm.trim();
    if trimmed.is_empty() {
        return false;
    }
    let low = trimmed.to_ascii_lowercase();
    let mut changed = false;

    // Scoreboard format: "ᴍᴏɴᴇʏ: 5000000" / "MONEY: 5000000" / "MONEY: $5,000,000"
    if let Some(pos) = low.find("money:") {
        let after = trimmed[pos + 6..]
            .trim_start_matches(|c: char| matches!(c, ' ' | ':' | '|' | '»' | '•'))
            .trim();
        if !after.is_empty() && after.chars().any(|c| c.is_ascii_digit()) {
            let val = after.to_string();
            if rt.money.as_deref() != Some(val.as_str()) {
                rt.money = Some(val);
                changed = true;
            }
        }
    }

    // Scoreboard format: "ʟᴇᴠᴇʟ: [XXXV-★ 452]" -> level = 452
    if let Some(pos) = low.find("level:") {
        let after = &trimmed[pos + 6..];
        let mut last_num: Option<u32> = None;
        let mut cur = String::new();
        for ch in after.chars() {
            if ch.is_ascii_digit() || (!cur.is_empty() && ch == ',') {
                cur.push(ch);
            } else if !cur.is_empty() {
                if let Ok(n) = cur.replace(',', "").parse::<u32>() {
                    last_num = Some(n);
                }
                cur.clear();
            }
        }
        if !cur.is_empty()
            && let Ok(n) = cur.replace(',', "").parse::<u32>()
        {
            last_num = Some(n);
        }
        if let Some(lv) = last_num
            && rt.scoreboard_level != Some(lv)
        {
            rt.scoreboard_level = Some(lv);
            changed = true;
        }
    }

    changed
}

#[derive(Clone, Debug, Default)]
struct PrestigeSlotInfo {
    current: Option<String>,
    next: Option<String>,
    req_level: Option<u32>,
    req_money: Option<String>,
}

fn parse_prestige_slot_info(lines: &[String], primary_kw: &str) -> PrestigeSlotInfo {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Section {
        Header,
        Requirements,
        Rewards,
    }

    let mut info = PrestigeSlotInfo::default();
    let mut section = Section::Header;

    let extract_all_nums = |s: &str| -> Vec<String> {
        let mut out = Vec::new();
        let mut cur = String::new();
        for ch in s.chars() {
            if ch.is_ascii_digit() || (!cur.is_empty() && ch == ',') {
                cur.push(ch);
            } else if !cur.is_empty() {
                let cleaned = cur.trim_end_matches(',').replace(',', "");
                if !cleaned.is_empty() {
                    out.push(cleaned);
                }
                cur.clear();
            }
        }
        if !cur.is_empty() {
            let cleaned = cur.trim_end_matches(',').replace(',', "");
            if !cleaned.is_empty() {
                out.push(cleaned);
            }
        }
        out
    };

    for raw_line in lines {
        let norm = normalize_mc_font(raw_line);
        let trimmed = norm.trim();
        if trimmed.is_empty() {
            continue;
        }
        let low = trimmed.to_ascii_lowercase();

        if low.contains("requirement")
            || low.contains("yêu cầu")
            || low.contains("yeu cau")
            || low.contains("điều kiện")
            || low.contains("dieu kien")
        {
            section = Section::Requirements;
            continue;
        }
        if low.contains("reward")
            || low.contains("phần thưởng")
            || low.contains("phan thuong")
        {
            section = Section::Rewards;
            continue;
        }

        // Only extract current Prestige / Ascension level from Header lines — NEVER from Requirements or Rewards!
        if section == Section::Header && info.current.is_none() {
            let is_action_footer = low.contains("bấm vào đây")
                || low.contains("bam vao day")
                || low.contains("click to");
            if !is_action_footer && low.contains(primary_kw) {
                let nums = extract_all_nums(trimmed);
                if nums.len() >= 2 {
                    info.current = Some(nums[0].clone());
                    info.next = Some(nums[1].clone());
                } else if nums.len() == 1
                    && !low.contains("next")
                    && !low.contains("tiếp theo")
                    && !low.contains("cost")
                    && !low.contains("giá")
                {
                    info.current = Some(nums[0].clone());
                } else if nums.is_empty() {
                    // Fallback: Roman numerals like "ASCENSION I -> II" or "PRESTIGE XXXV -> XXXVI"
                    let arrow_split = trimmed
                        .split_once("->")
                        .or_else(|| trimmed.split_once('→'))
                        .or_else(|| trimmed.split_once('➜'))
                        .or_else(|| trimmed.split_once('➡'));
                    if let Some((left, right)) = arrow_split {
                        let left_tok = left.split_whitespace().last().unwrap_or("");
                        let right_tok = right.split_whitespace().next().unwrap_or("");
                        if let Some(cur_n) = parse_roman_numeral(left_tok) {
                            info.current = Some(cur_n.to_string());
                            if let Some(next_n) = parse_roman_numeral(right_tok) {
                                info.next = Some(next_n.to_string());
                            }
                        }
                    }
                }
            } else if !is_action_footer
                && (low.contains("current") || low.contains("hiện tại") || low.contains("hien tai"))
                && !low.contains("level")
                && !low.contains("money")
            {
                let nums = extract_all_nums(trimmed);
                if let Some(first) = nums.first() {
                    info.current = Some(first.clone());
                }
            }
        }

        // Hidden background requirements (used ONLY internally by Auto Prestige, never shown in Money/Prestige/Ascension)
        if section != Section::Rewards {
            if info.req_level.is_none()
                && (low.contains("level:")
                    || low.contains("level :")
                    || low.contains("| level")
                    || low.contains("cấp:"))
            {
                let nums = extract_all_nums(trimmed);
                if let Some(first) = nums.first()
                    && let Ok(lv) = first.parse::<u32>()
                {
                    info.req_level = Some(lv);
                }
            }
            if info.req_money.is_none()
                && (low.contains("money:") || low.contains("money :") || low.contains("| money"))
            {
                if let Some(pos) = low.find("money") {
                    let after = trimmed[pos + 5..]
                        .trim_start_matches(|c: char| matches!(c, ':' | ' ' | '|' | '-'))
                        .trim();
                    if !after.is_empty() && after.chars().any(|c| c.is_ascii_digit()) {
                        info.req_money = Some(after.to_string());
                    }
                }
            }
        }
    }

    info
}

async fn run_single_auto_prestige_check(
    bot: &Client,
    manager: &Arc<BotManager>,
    runner: &Arc<AccountRunner>,
    session_id: u64,
    allow_click: bool,
) -> bool {
    let Some(acc) = manager.get_account(&runner.account_id) else {
        return false;
    };
    if !runner.is_session_valid(bot, session_id) {
        return false;
    }

    let prev_waiting_warp = {
        let mut rt = runner.inner.lock();
        let w = rt.waiting_for_warp_menu;
        rt.waiting_for_warp_menu = false;
        w
    };

    let map_cfg = manager.get_map_for_account(&acc);
    let start_pos_overall = bot.position();
    let mut locked_for_prestige = false;
    let mut did_prestige = false;
    let mut consecutive = 0usize;

    loop {
        if consecutive >= 5 || !runner.is_session_valid(bot, session_id) {
            break;
        }
        let Some(_menu_id) = open_command_gui_raw(bot, runner, session_id, "/prestige", 3200).await else {
            break;
        };
        sleep(Duration::from_millis(350)).await;

        let slot13_info = bot
            .get_inventory()
            .contents()
            .and_then(|c| c.get(12).map(collect_stack_text_lines))
            .map(|lines| parse_prestige_slot_info(&lines, "prestige"))
            .unwrap_or_default();

        let slot15_info = bot
            .get_inventory()
            .contents()
            .and_then(|c| c.get(14).map(collect_stack_text_lines))
            .map(|lines| parse_prestige_slot_info(&lines, "ascension"))
            .unwrap_or_default();

        {
            let mut rt = runner.inner.lock();
            if rt.session_id == session_id {
                if slot13_info.current.is_some() {
                    rt.prestige = slot13_info.current.clone();
                }
                if slot13_info.req_level.is_some() {
                    rt.prestige_req_level = slot13_info.req_level;
                }
                if slot13_info.req_money.is_some() {
                    rt.prestige_req_money = slot13_info.req_money.clone();
                }
                if slot15_info.current.is_some() {
                    rt.ascension = slot15_info.current.clone();
                }
            }
        }
        manager.emit_state();

        let cur_xp = current_bot_level(bot, runner);
        let meets_level = slot13_info
            .req_level
            .is_some_and(|req_lv| req_lv > 0 && cur_xp >= req_lv);
        let cur_money_str = runner.inner.lock().money.clone();
        let meets_money = match (
            cur_money_str.as_deref().and_then(parse_money_amount),
            slot13_info.req_money.as_deref().and_then(parse_money_amount),
        ) {
            (Some(have), Some(need)) => have >= need,
            _ => true,
        };

        if allow_click && meets_level && meets_money {
            // Lock out Event::Chat (says_ac_off) & watchdog BEFORE clicking Prestige so nothing
            // starts walking on Map 1 while server teleports the bot back to Map 1!
            {
                let mut rt = runner.inner.lock();
                if rt.session_id == session_id {
                    rt.dang_thuc_thi_vao_dao = true;
                    rt.autoclick_sent = false;
                    rt.watching_autoclick_chat = false;
                    locked_for_prestige = true;
                }
            }

            let cur_p = slot13_info.current.as_deref().unwrap_or("?");
            let next_p = slot13_info.next.as_deref().unwrap_or("?");
            let req_lv = slot13_info.req_level.unwrap_or(0);
            manager.log_acc(
                &acc.id,
                &acc.username,
                "system",
                format!(
                    "Auto Prestige: đủ cấp (Lv.{cur_xp} ≥ Lv.{req_lv}) — bấm ô 13 để Prestige {cur_p} → {next_p}..."
                ),
            );

            let pos_before_click = bot.position();
            let h = bot.get_inventory();
            if h.id() != 0 {
                h.left_click(12usize);
            }

            // Poll up to 2.0s so slow server teleports to Map 1 or XP resets are never missed
            let mut updated_info: Option<PrestigeSlotInfo> = None;
            let mut advanced = false;
            for step_i in 0..10 {
                sleep(Duration::from_millis(200)).await;
                if !runner.is_session_valid(bot, session_id) {
                    break;
                }
                let info_now = {
                    let h = bot.get_inventory();
                    if h.id() != 0 { h.contents() } else { None }
                }
                .and_then(|c| c.get(12).map(collect_stack_text_lines))
                .map(|lines| parse_prestige_slot_info(&lines, "prestige"));
                let pos_now = bot.position();
                let teleported_on_prestige = pos_now.distance_to(pos_before_click) > 6.0
                    || (map_cfg.id != "map1" && is_at_sanh(pos_now));
                let xp_dropped = current_bot_level(bot, runner) < cur_xp;
                let changed_now = match &info_now {
                    Some(new_i) => {
                        (new_i.current != slot13_info.current && new_i.current.is_some())
                            || xp_dropped
                            || teleported_on_prestige
                    }
                    None => xp_dropped || teleported_on_prestige,
                };
                updated_info = info_now;
                if changed_now {
                    advanced = true;
                    // Give server teleport a brief settle before reading next GUI or warping
                    if step_i < 8 {
                        sleep(Duration::from_millis(350)).await;
                    }
                    break;
                }
            }

            if let Some(new_i) = updated_info {
                let mut rt = runner.inner.lock();
                if rt.session_id == session_id {
                    if new_i.current.is_some() {
                        rt.prestige = new_i.current.clone();
                    }
                    if new_i.req_level.is_some() {
                        rt.prestige_req_level = new_i.req_level;
                    }
                    if new_i.req_money.is_some() {
                        rt.prestige_req_money = new_i.req_money.clone();
                    }
                }
            }

            let h = bot.get_inventory();
            if h.id() != 0 {
                h.close();
            }
            sleep(Duration::from_millis(300)).await;

            if advanced {
                did_prestige = true;
                consecutive += 1;
                manager.log_acc(
                    &acc.id,
                    &acc.username,
                    "success",
                    format!("🌟 Auto Prestige thành công: Prestige {cur_p} → {next_p}!"),
                );
                manager.emit_state();
                // Loop again to read updated next requirement & check if eligible for another prestige
                continue;
            } else {
                manager.log_acc(
                    &acc.id,
                    &acc.username,
                    "warn",
                    format!(
                        "Auto Prestige: đã bấm ô 13 nhưng chưa lên Prestige (có thể chưa đủ Money: {}).",
                        slot13_info.req_money.as_deref().unwrap_or("?")
                    ),
                );
                break;
            }
        } else {
            let h = bot.get_inventory();
            if h.id() != 0 {
                h.close();
            }
            if consecutive == 0 && let Some(req_lv) = slot13_info.req_level {
                manager.log_acc(
                    &acc.id,
                    &acc.username,
                    "system",
                    format!(
                        "Auto Prestige: Prestige hiện tại {} — cần Lv.{req_lv} (đang Lv.{cur_xp}), Money: {}.",
                        slot13_info.current.as_deref().unwrap_or("?"),
                        slot13_info.req_money.as_deref().unwrap_or("?"),
                    ),
                );
            }
            break;
        }
    }

    // Safety net: if server teleported us to Map 1 / elsewhere during the check, ALWAYS trigger warp back!
    if !did_prestige && runner.is_session_valid(bot, session_id) {
        let end_pos = bot.position();
        if end_pos.distance_to(start_pos_overall) > 6.0
            || (map_cfg.id != "map1" && map_cfg.mode != "lobby" && is_at_sanh(end_pos))
        {
            did_prestige = true;
        }
    }

    {
        let mut rt = runner.inner.lock();
        if rt.session_id == session_id {
            rt.waiting_for_warp_menu = prev_waiting_warp;
            // Keep dang_thuc_thi_vao_dao locked when did_prestige == true until warp_to_selected_map_and_resume takes over
            if locked_for_prestige && !did_prestige {
                rt.dang_thuc_thi_vao_dao = false;
            }
        }
    }
    manager.emit_state();
    did_prestige
}

fn start_auto_prestige_loop(
    bot: Client,
    manager: Arc<BotManager>,
    runner: Arc<AccountRunner>,
    session_id: u64,
) {
    let mut rt = runner.inner.lock();
    if let Some(old) = rt.prestige_task.take() {
        old.abort();
    }

    let mgr = Arc::clone(&manager);
    let rnr = Arc::clone(&runner);
    let handle = tokio::spawn(async move {
        let mut last_attempt = Instant::now() - Duration::from_secs(60);
        let mut initial_checked = false;

        loop {
            if !rnr.is_session_valid(&bot, session_id) {
                break;
            }
            let Some(acc) = mgr.get_account(&rnr.account_id) else {
                break;
            };
            if !acc.auto_prestige {
                break;
            }

            let (busy, req_lv_opt) = {
                let rt = rnr.inner.lock();
                (rt.dang_thuc_thi_vao_dao, rt.prestige_req_level)
            };

            if !busy {
                let cur_xp = current_bot_level(&bot, &rnr);
                let should_check = if !initial_checked || req_lv_opt.is_none() {
                    true
                } else if let Some(req_lv) = req_lv_opt {
                    req_lv > 0 && cur_xp >= req_lv && last_attempt.elapsed() >= Duration::from_secs(18)
                } else {
                    false
                };

                if should_check {
                    initial_checked = true;
                    last_attempt = Instant::now();
                    let did_prestige =
                        run_single_auto_prestige_check(&bot, &mgr, &rnr, session_id, true).await;
                    if did_prestige {
                        if rnr.is_session_valid(&bot, session_id) {
                            sleep(Duration::from_millis(500)).await;
                            warp_to_selected_map_and_resume(
                                bot.clone(),
                                Arc::clone(&mgr),
                                Arc::clone(&rnr),
                                session_id,
                                "Sau khi Prestige",
                            )
                            .await;
                        } else {
                            let mut rt = rnr.inner.lock();
                            if rt.session_id == session_id {
                                rt.dang_thuc_thi_vao_dao = false;
                            }
                        }
                    }
                }
            }

            sleep(Duration::from_secs(4)).await;
        }

        let mut rt = rnr.inner.lock();
        if rt.session_id == session_id {
            rt.prestige_task = None;
        }
    });

    rt.prestige_task = Some(handle);
}

async fn scan_account_stats_and_prestige(
    bot: &Client,
    manager: &Arc<BotManager>,
    runner: &Arc<AccountRunner>,
    session_id: u64,
) {
    let Some(acc) = manager.get_account(&runner.account_id) else {
        return;
    };
    if !runner.is_session_valid(bot, session_id) {
        return;
    }

    let prev_waiting_warp = {
        let mut rt = runner.inner.lock();
        let w = rt.waiting_for_warp_menu;
        rt.waiting_for_warp_menu = false;
        w
    };

    let mut found_money: Option<String> = runner.inner.lock().money.clone();
    let mut found_prestige: Option<String> = None;
    let mut found_ascension: Option<String> = None;
    let mut found_req_level: Option<u32> = None;
    let mut found_req_money: Option<String> = None;

    // 1) Auto-scan /stats (9x6) so the Stats table is immediately populated upon joining the cluster
    //    (Money primarily comes from the live Boxmining scoreboard, with /stats as fallback)
    if open_command_gui_raw(bot, runner, session_id, "/stats", 2800)
        .await
        .is_some()
    {
        sleep(Duration::from_millis(350)).await;
        if let Ok(mut snap) =
            BotManager::snapshot_current_container(bot, &acc.id, &acc.username, "Stats")
        {
            while snap.slots.len() < 54 {
                snap.slots.push(None);
            }
            if found_money.is_none() {
                let h = bot.get_inventory();
                for st in h.contents().unwrap_or_default() {
                    let lines = collect_stack_text_lines(&st);
                    if !lines.is_empty() {
                        found_money = extract_money_from_lines(&lines);
                        if found_money.is_some() {
                            break;
                        }
                    }
                }
            }
            let mut rt = runner.inner.lock();
            if rt.session_id == session_id {
                rt.stats_gui = Some(snap);
            }
        }
        let h = bot.get_inventory();
        if h.id() != 0 {
            h.close();
        }
        sleep(Duration::from_millis(250)).await;
    }

    if !runner.is_session_valid(bot, session_id) {
        return;
    }

    // 1b) Auto-scan /mastery so the Mastery table is immediately populated upon joining the cluster
    if open_command_gui_raw(bot, runner, session_id, "/mastery", 2800)
        .await
        .is_some()
    {
        sleep(Duration::from_millis(350)).await;
        if let Ok(snap) =
            BotManager::snapshot_current_container(bot, &acc.id, &acc.username, "Mastery")
        {
            let mut rt = runner.inner.lock();
            if rt.session_id == session_id {
                rt.mastery_gui = Some(snap);
            }
        }
        let h = bot.get_inventory();
        if h.id() != 0 {
            h.close();
        }
        sleep(Duration::from_millis(250)).await;
    }

    if !runner.is_session_valid(bot, session_id) {
        return;
    }

    // 2) /prestige -> 9x3 grid: scan slot 13 (0-based 12) for Prestige and slot 15 (0-based 14) for Ascension.
    //    If a slot's tooltip already holds the level (e.g. "PRESTIGE 35 -> 36"), do not click unless needed
    //    so passive checks never accidentally spend money/levels; if it's a sub-menu button without a number, click to inspect!
    if let Some(menu_id) = open_command_gui_raw(bot, runner, session_id, "/prestige", 3200).await {
        sleep(Duration::from_millis(350)).await;
        let mut slot13_is_direct_action = false;
        let mut slot15_is_direct_action = false;

        {
            let h = bot.get_inventory();
            let contents = h.contents().unwrap_or_default();
            if let Some(s13) = contents.get(12) {
                let lines13 = collect_stack_text_lines(s13);
                slot13_is_direct_action = lines13.iter().any(|l| {
                    let low = normalize_mc_font(l).to_ascii_lowercase();
                    low.contains("bấm vào đây")
                        || low.contains("bam vao day")
                        || low.contains("click to prestige")
                        || low.contains("requirement")
                        || low.contains("yêu cầu")
                });
                let info13 = parse_prestige_slot_info(&lines13, "prestige");
                if info13.current.is_some() {
                    found_prestige = info13.current;
                }
                if info13.req_level.is_some() {
                    found_req_level = info13.req_level;
                }
                if info13.req_money.is_some() {
                    found_req_money = info13.req_money;
                }
            }
            if let Some(s15) = contents.get(14) {
                let lines15 = collect_stack_text_lines(s15);
                slot15_is_direct_action = lines15.iter().any(|l| {
                    let low = normalize_mc_font(l).to_ascii_lowercase();
                    low.contains("bấm vào đây")
                        || low.contains("bam vao day")
                        || low.contains("click to ascen")
                        || low.contains("requirement")
                        || low.contains("yêu cầu")
                });
                let info15 = parse_prestige_slot_info(&lines15, "ascension");
                if info15.current.is_some() {
                    found_ascension = info15.current;
                }
            }
        }

        // Click slot 13 (0-based 12) if tooltip didn't reveal Prestige and it is a sub-menu button
        if found_prestige.is_none() && !slot13_is_direct_action {
            let h = bot.get_inventory();
            if h.id() != 0 {
                bot.ecs
                    .lock()
                    .entity_mut(bot.entity)
                    .insert(WaitingForInventoryOpen);
                h.left_click(12usize);
            }
            let dl = Instant::now() + Duration::from_millis(1600);
            while Instant::now() < dl {
                sleep(Duration::from_millis(100)).await;
                let sub_opened = bot
                    .get_component::<Inventory>()
                    .map(|inv| inv.id != 0 && inv.id != menu_id && inv.container_menu.is_some())
                    .unwrap_or(false);
                if sub_opened {
                    sleep(Duration::from_millis(250)).await;
                    let h = bot.get_inventory();
                    for st in h.contents().unwrap_or_default() {
                        let info = parse_prestige_slot_info(&collect_stack_text_lines(&st), "prestige");
                        if info.current.is_some() {
                            found_prestige = info.current;
                            if info.req_level.is_some() {
                                found_req_level = info.req_level;
                            }
                            if info.req_money.is_some() {
                                found_req_money = info.req_money;
                            }
                            break;
                        }
                    }
                    if h.id() != 0 {
                        h.close();
                    }
                    break;
                }
            }
        }

        // Click slot 15 (0-based 14) if tooltip didn't reveal Ascension and it is a sub-menu button
        if found_ascension.is_none() && !slot15_is_direct_action {
            let still_main = bot
                .get_component::<Inventory>()
                .map(|inv| inv.id == menu_id && inv.id != 0)
                .unwrap_or(false);
            let cur_mid = if still_main {
                Some(menu_id)
            } else {
                open_command_gui_raw(bot, runner, session_id, "/prestige", 2800).await
            };
            if let Some(mid2) = cur_mid {
                sleep(Duration::from_millis(250)).await;
                let h = bot.get_inventory();
                if h.id() != 0 {
                    bot.ecs
                        .lock()
                        .entity_mut(bot.entity)
                        .insert(WaitingForInventoryOpen);
                    h.left_click(14usize);
                }
                let dl = Instant::now() + Duration::from_millis(1600);
                while Instant::now() < dl {
                    sleep(Duration::from_millis(100)).await;
                    let sub_opened = bot
                        .get_component::<Inventory>()
                        .map(|inv| inv.id != 0 && inv.id != mid2 && inv.container_menu.is_some())
                        .unwrap_or(false);
                    if sub_opened {
                        sleep(Duration::from_millis(250)).await;
                        let h = bot.get_inventory();
                        for st in h.contents().unwrap_or_default() {
                            let info = parse_prestige_slot_info(&collect_stack_text_lines(&st), "ascension");
                            if info.current.is_some() {
                                found_ascension = info.current;
                                break;
                            }
                        }
                        break;
                    }
                }
            }
        }

        let h = bot.get_inventory();
        if h.id() != 0 {
            h.close();
        }
        sleep(Duration::from_millis(250)).await;
    }

    let live_lv = current_bot_level(bot, runner);

    {
        let mut rt = runner.inner.lock();
        if rt.session_id == session_id {
            if found_money.is_some() {
                rt.money = found_money.clone();
            }
            if found_prestige.is_some() {
                rt.prestige = found_prestige.clone();
            }
            if found_ascension.is_some() {
                rt.ascension = found_ascension.clone();
            }
            if found_req_level.is_some() {
                rt.prestige_req_level = found_req_level;
            }
            if found_req_money.is_some() {
                rt.prestige_req_money = found_req_money.clone();
            }
            rt.waiting_for_warp_menu = prev_waiting_warp;
        }
    }

    if found_money.is_some() || found_prestige.is_some() || found_ascension.is_some() || live_lv > 0 {
        manager.log_acc(
            &acc.id,
            &acc.username,
            "system",
            format!(
                "Thống kê: Lv.{live_lv} | Tiền = {} | Prestige = {} | Ascension = {}",
                found_money.as_deref().unwrap_or("—"),
                found_prestige.as_deref().unwrap_or("—"),
                found_ascension.as_deref().unwrap_or("—"),
            ),
        );
    }
    manager.emit_state();
}

async fn nhan_qua_daily(
    bot: &Client,
    manager: &Arc<BotManager>,
    runner: &Arc<AccountRunner>,
    session_id: u64,
) {
    if !manager.is_auto_daily_enabled() {
        return;
    }
    let Some(acc) = manager.get_account(&runner.account_id) else {
        return;
    };
    if !runner.is_session_valid(bot, session_id) {
        return;
    }

    let h = bot.get_inventory();
    if h.id() != 0 {
        h.close();
        sleep(Duration::from_millis(300)).await;
    }

    bot.ecs
        .lock()
        .entity_mut(bot.entity)
        .insert(WaitingForInventoryOpen);
    bot.chat("/daily".to_string());
    manager.log_acc(
        &acc.id,
        &acc.username,
        "system",
        "Đang mở /daily để nhận quà hàng ngày...",
    );

    match bot.wait_for_container_open(Some(70)).await {
        Some(handle) => {
            sleep(Duration::from_millis(350)).await;
            if !runner.is_session_valid(bot, session_id) {
                handle.close();
                return;
            }
            let contents = handle.contents().unwrap_or_default();
            let center_slot = if contents.len() == 9 {
                4
            } else if !contents.is_empty() {
                contents.len() / 2
            } else {
                4
            };
            handle.left_click(center_slot);
            manager.log_acc(
                &acc.id,
                &acc.username,
                "success",
                format!("Đã bấm ô giữa (slot {center_slot}) nhận quà /daily!"),
            );
            sleep(Duration::from_millis(500)).await;
            handle.close();
            sleep(Duration::from_millis(500)).await;
        }
        _ => {
            manager.log_acc(
                &acc.id,
                &acc.username,
                "system",
                "Không thấy menu /daily mở (có thể đã nhận trước đó), tiếp tục...",
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn warp_to_afk_via_command(
    bot: &Client,
    manager: &Arc<BotManager>,
    runner: &Arc<AccountRunner>,
    session_id: u64,
    target_in_afk: Coord,
    acc_id: &str,
    username: &str,
    context_label: &str,
    check_task_cancel: bool,
) -> bool {
    let target_vec = target_in_afk.to_vec3();
    if bot.position().distance_to(target_vec) < 300.0 {
        return true;
    }

    stop_pathfinding_clean(bot).await;
    bot.walk(WalkDirection::None);
    disable_sprint(bot);

    if bot
        .get_component::<Inventory>()
        .is_some_and(|inv| inv.id != 0 || inv.container_menu.is_some())
    {
        bot.get_inventory().close();
        sleep(Duration::from_millis(200)).await;
    }

    for attempt in 1..=3u8 {
        if !runner.is_session_valid(bot, session_id)
            || (check_task_cancel && runner.is_task_cancelled())
            || is_at_hub(bot.position())
        {
            return false;
        }
        if bot.position().distance_to(target_vec) < 300.0 {
            return true;
        }

        manager.log_acc(
            acc_id,
            username,
            "system",
            format!("🌀 {context_label}: gửi lệnh /warp afk để vào khu AFK (lần {attempt}/3)..."),
        );
        bot.chat("/warp afk");

        let deadline = Instant::now() + Duration::from_millis(5500);
        while Instant::now() < deadline {
            sleep(Duration::from_millis(100)).await;
            if !runner.is_session_valid(bot, session_id)
                || (check_task_cancel && runner.is_task_cancelled())
            {
                return false;
            }
            if bot.position().distance_to(target_vec) < 300.0 {
                let chunk_deadline = Instant::now() + Duration::from_millis(1200);
                while Instant::now() < chunk_deadline {
                    let cp = bot.position();
                    let cbp = BlockPos::new(
                        cp.x.floor() as i32,
                        cp.y.floor() as i32,
                        cp.z.floor() as i32,
                    );
                    if is_chunk_loaded_at(bot, cbp) {
                        break;
                    }
                    sleep(Duration::from_millis(80)).await;
                }
                sleep(Duration::from_millis(220)).await;
                let p = bot.position();
                manager.log_acc(
                    acc_id,
                    username,
                    "success",
                    format!(
                        "✅ {context_label}: đã vào khu AFK bằng /warp afk ({:.2}, {:.2}, {:.2})!",
                        p.x, p.y, p.z
                    ),
                );
                return true;
            }
        }
        sleep(Duration::from_millis(900)).await;
    }

    false
}

async fn di_vao_khu_afk(
    bot: &Client,
    manager: &Arc<BotManager>,
    runner: &Arc<AccountRunner>,
    session_id: u64,
    map_cfg: &MapConfig,
) -> bool {
    let Some(acc) = manager.get_account(&runner.account_id) else {
        return false;
    };

    // Hard guard: NEVER warp to AFK while still stuck on the main Hub!
    if is_at_hub(bot.position()) {
        stop_pathfinding_clean(bot).await;
        manager.log_acc(
            &acc.id,
            &acc.username,
            "warn",
            "🚫 Bot đang ở Hub — hủy đi vào khu AFK để tránh đi linh tinh ở Hub!",
        );
        runner.set_phase("online");
        manager.emit_state();
        return false;
    }

    runner.set_phase("navigating");
    manager.emit_state();

    let afk_spot = map_cfg.mine_position;
    let afk_vec = afk_spot.to_vec3();

    let already_in_afk = bot.position().distance_to(afk_vec) < 300.0;

    if already_in_afk {
        manager.log_acc(
            &acc.id,
            &acc.username,
            "system",
            "Bot đã ở trong khu AFK — bỏ qua lệnh /warp afk.",
        );
    } else {
        let entered_afk = warp_to_afk_via_command(
            bot,
            manager,
            runner,
            session_id,
            afk_spot,
            &acc.id,
            &acc.username,
            "Khu AFK",
            false,
        )
        .await;
        if !runner.is_session_valid(bot, session_id) {
            return false;
        }
        if !entered_afk {
            stop_pathfinding_clean(bot).await;
            disable_sprint(bot);
            let p = bot.position();
            manager.log_acc(
                &acc.id,
                &acc.username,
                "warn",
                format!(
                    "⚠️ Chưa vào được khu AFK bằng /warp afk (đang ở {:.1}, {:.0}, {:.1}) — sẽ tự thử lại!",
                    p.x, p.y, p.z
                ),
            );
            runner.set_phase("online");
            manager.emit_state();
            return false;
        }
    }

    for (i, wp) in map_cfg.waypoints.iter().enumerate() {
        if !runner.is_session_valid(bot, session_id) {
            return false;
        }
        manager.log_acc(
            &acc.id,
            &acc.username,
            "system",
            format!(
                "Đang di chuyển qua mốc trung gian {}/{} trong khu AFK...",
                i + 1,
                map_cfg.waypoints.len()
            ),
        );
        let wp_label = format!("mốc AFK {}/{}", i + 1, map_cfg.waypoints.len());
        let _ = navigate_to_coord(bot, manager, runner, session_id, *wp, 2.0, &wp_label).await;
    }

    if !runner.is_session_valid(bot, session_id) {
        return false;
    }

    manager.log_acc(
        &acc.id,
        &acc.username,
        "system",
        format!(
            "Đang di chuyển tới vị trí AFK ({}, {}, {})...",
            afk_spot.x, afk_spot.y, afk_spot.z
        ),
    );

    if !is_chunk_loaded_at(bot, afk_spot.to_block_pos()) {
        let wait_deadline = Instant::now() + Duration::from_millis(600);
        while Instant::now() < wait_deadline {
            if !runner.is_session_valid(bot, session_id) {
                return false;
            }
            if is_chunk_loaded_at(bot, afk_spot.to_block_pos()) {
                break;
            }
            sleep(Duration::from_millis(75)).await;
        }
    }

    let afk_in_water = is_coord_near_water(bot, afk_spot, 3);
    let arrived_afk = if afk_in_water {
        manager.log_acc(
            &acc.id,
            &acc.username,
            "system",
            "💧 Phát hiện vị trí AFK ở khu vực nước — đi thẳng xuống nước tới điểm AFK...",
        );
        navigate_to_water_target(
            bot,
            manager,
            runner,
            session_id,
            afk_spot,
            0.9,
            "vị trí AFK",
            false,
            false,
        )
        .await
    } else {
        navigate_to_coord(bot, manager, runner, session_id, afk_spot, 0.85, "vị trí AFK").await
    };
    stop_pathfinding_clean(bot).await;
    bot.walk(WalkDirection::None);
    disable_sprint(bot);
    if !arrived_afk {
        manager.log_acc(
            &acc.id,
            &acc.username,
            "warn",
            "Không thể tiếp cận sát vị trí AFK do bị chặn địa hình.",
        );
    }

    if !runner.is_session_valid(bot, session_id) {
        return false;
    }

    {
        let mut rt = runner.inner.lock();
        if rt.session_id == session_id && !runner.is_shutting_down() {
            rt.phase = "afk".to_string();
            rt.autoclick_sent = false;
            rt.thoi_gian_autoclick_cuoi = Instant::now();
        }
    }

    start_anti_afk(bot.clone(), Arc::clone(manager), Arc::clone(runner), session_id);
    start_afk_point_tracker(
        bot.clone(),
        Arc::clone(manager),
        Arc::clone(runner),
        session_id,
        afk_vec,
    );

    manager.log_acc(
        &acc.id,
        &acc.username,
        "success",
        format!(
            "Đã đến vị trí AFK ({}, {}, {}) — đứng yên AFK (mỗi 10 phút +1 điểm AFK)!",
            afk_spot.x, afk_spot.y, afk_spot.z
        ),
    );
    manager.emit_state();
    true
}

/// Cleanly returns the bot from the Collect / AFK zone back to its exact previous map & mode
/// WITHOUT wandering randomly:
/// - Resumes Farm Boss if `saved_boss_map` was active before collecting.
/// - For AFK accounts, walks directly back to the AFK spot inside the AFK zone (no unnecessary warp).
/// - For Lobby accounts, uses `/spawn` to return cleanly to Map 1 Sảnh.
/// - For Mine / Farm Mob accounts, ALWAYS exits the AFK zone via `/spawn` first, then calls
///   `vao_dao_with_opts(..., force_rewarp = true)` so it warps straight back to the exact old spot!
async fn return_bot_after_collect(
    bot: Client,
    manager: Arc<BotManager>,
    runner: Arc<AccountRunner>,
    session_id: u64,
    saved_boss_map: Option<(Option<String>, Vec<String>)>,
    collect_pos: Option<Coord>,
) {
    if !runner.is_session_valid(&bot, session_id) {
        return;
    }
    let Some(acc) = manager.get_account(&runner.account_id) else {
        return;
    };

    stop_pathfinding_clean(&bot).await;
    bot.walk(WalkDirection::None);
    disable_sprint(&bot);
    let h = bot.get_inventory();
    if h.id() != 0 {
        h.close();
        sleep(Duration::from_millis(220)).await;
    }

    let collect_vec = collect_pos
        .unwrap_or(Coord::new(5037.56, 50.0, 4969.34))
        .to_vec3();
    let in_afk_zone_now = |p: Vec3| p.distance_to(collect_vec) < 350.0 || p.x > 4000.0;

    // Case 1: Account was running Farm Boss before collecting -> exit AFK via /spawn and resume Boss Farm!
    if let Some((boss_id_opt, boss_queue)) = saved_boss_map
        && let Some((routes, start_idx)) =
            resolve_saved_boss_farm_state(boss_id_opt.as_deref(), &boss_queue)
    {
        if in_afk_zone_now(bot.position()) {
            for _ in 0..2 {
                if !runner.is_session_valid(&bot, session_id) {
                    return;
                }
                let _ = return_to_sanh_via_spawn(
                    &bot,
                    &manager,
                    &runner,
                    session_id,
                    &acc.id,
                    &acc.username,
                    "Rời khu AFK quay lại Farm Boss",
                )
                .await;
                if !in_afk_zone_now(bot.position()) {
                    break;
                }
                sleep(Duration::from_millis(700)).await;
            }
        }
        {
            let mut rt = runner.inner.lock();
            if rt.session_id == session_id {
                rt.dang_thuc_thi_vao_dao = false;
            }
        }
        let resume_label = routes
            .iter()
            .map(|r| r.boss_map_id.to_uppercase())
            .collect::<Vec<_>>()
            .join(" → ");
        manager.log_acc(
            &acc.id,
            &acc.username,
            "system",
            format!("Gom đồ xong — tự động quay lại Farm Boss {resume_label}..."),
        );
        spawn_boss_farm_task(bot, manager, runner, session_id, routes, start_idx);
        return;
    }

    let return_map = manager.get_map_for_account(&acc);
    if !return_map.released {
        let mut rt = runner.inner.lock();
        if rt.session_id == session_id {
            rt.dang_thuc_thi_vao_dao = false;
            rt.phase = "online".to_string();
        }
        drop(rt);
        manager.emit_state();
        return;
    }

    // Case 2: AFK account -> stay inside AFK zone and walk cleanly back to the AFK spot!
    if return_map.mode == "afk" {
        manager.log_acc(
            &acc.id,
            &acc.username,
            "system",
            format!("Gom đồ xong — quay lại vị trí AFK [{}]...", return_map.name),
        );
        start_auto_hoisuc_loop(bot.clone(), Arc::clone(&manager), Arc::clone(&runner), session_id);
        start_auto_pv_deposit_loop(bot.clone(), Arc::clone(&manager), Arc::clone(&runner), session_id);
        di_vao_khu_afk(&bot, &manager, &runner, session_id, &return_map).await;
        {
            let mut rt = runner.inner.lock();
            if rt.session_id == session_id {
                rt.dang_thuc_thi_vao_dao = false;
            }
        }
        manager.emit_state();
        return;
    }

    // Case 3: Lobby (Sảnh) account -> /spawn back to Sảnh and stand still!
    if return_map.mode == "lobby" {
        manager.log_acc(
            &acc.id,
            &acc.username,
            "system",
            "Gom đồ xong — dùng /spawn quay lại Sảnh Map 1...",
        );
        let _ = return_to_sanh_via_spawn(
            &bot,
            &manager,
            &runner,
            session_id,
            &acc.id,
            &acc.username,
            "Quay lại Sảnh sau khi gom đồ",
        )
        .await;
        stop_pathfinding_clean(&bot).await;
        {
            let mut rt = runner.inner.lock();
            if rt.session_id == session_id {
                rt.dang_thuc_thi_vao_dao = false;
                rt.warp_selected = true;
                rt.phase = "online".to_string();
            }
        }
        manager.emit_state();
        start_anti_afk(bot, manager, runner, session_id);
        return;
    }

    // Case 4: Mine / Farm Mob account -> ALWAYS exit AFK zone via /spawn FIRST so /warps works
    // reliably and bot NEVER tries to walk across the AFK island!
    manager.log_acc(
        &acc.id,
        &acc.username,
        "system",
        format!(
            "Gom đồ xong — rời khu AFK và warp quay lại [{}] tiếp tục hoạt động cũ...",
            return_map.name
        ),
    );
    if in_afk_zone_now(bot.position()) {
        for _ in 0..2 {
            if !runner.is_session_valid(&bot, session_id) {
                return;
            }
            let _ = return_to_sanh_via_spawn(
                &bot,
                &manager,
                &runner,
                session_id,
                &acc.id,
                &acc.username,
                "Rời khu AFK về Map 1",
            )
            .await;
            if !in_afk_zone_now(bot.position()) {
                break;
            }
            sleep(Duration::from_millis(750)).await;
        }
    }

    if !runner.is_session_valid(&bot, session_id) {
        return;
    }

    // Hand off directly to `vao_dao_with_opts(..., force_rewarp = true)` with zero idle gap!
    {
        let mut rt = runner.inner.lock();
        if rt.session_id == session_id {
            rt.dang_thuc_thi_vao_dao = false;
            rt.warp_selected = false;
            rt.waiting_for_warp_menu = false;
            rt.phase = "warping".to_string();
        }
    }
    vao_dao_with_opts(bot, manager, runner, session_id, true).await;
}

async fn gom_do_account(
    bot: Client,
    manager: Arc<BotManager>,
    runner: Arc<AccountRunner>,
    session_id: u64,
    req: CollectRequest,
) {
    let Some(acc) = manager.get_account(&runner.account_id) else {
        return;
    };

    runner.cancel_nav();
    let (was_server_ac, saved_boss_map) = {
        let mut rt = runner.inner.lock();
        if runner.is_shutting_down() || !bot.logged_in() || rt.session_id != session_id {
            return;
        }
        if let Some(h) = rt.killaura_task.take() {
            h.abort();
        }
        if let Some(h) = rt.nuker_task.take() {
            h.abort();
        }
        if let Some(h) = rt.mine_tool_task.take() {
            h.abort();
        }
        if let Some(h) = rt.afk_task.take() {
            h.abort();
        }
        if let Some(h) = rt.prestige_task.take() {
            h.abort();
        }
        let prev_ac = rt.autoclick_sent && !rt.autoclick_need_block;
        let prev_boss_map = rt.boss_farm_map.take();
        let prev_boss_queue = std::mem::take(&mut rt.boss_farm_queue);
        let prev_boss = if prev_boss_map.is_some() || !prev_boss_queue.is_empty() {
            Some((prev_boss_map, prev_boss_queue))
        } else {
            None
        };
        rt.afk_entered_at = None;
        rt.watching_autoclick_chat = false;
        rt.dang_thuc_thi_vao_dao = true;
        rt.waiting_for_warp_menu = false;
        rt.autoclick_sent = false;
        rt.phase = "collecting".to_string();
        (prev_ac, prev_boss)
    };
    stop_pathfinding_clean(&bot).await;
    if was_server_ac && runner.is_session_valid(&bot, session_id) {
        stop_autoclick_for_nuker_return(&bot, &manager, &runner, session_id, Some(true)).await;
    }
    manager.emit_state();

    let finish = |phase: &str| {
        let mut rt = runner.inner.lock();
        if rt.session_id == session_id {
            rt.dang_thuc_thi_vao_dao = false;
            rt.phase = phase.to_string();
        }
        drop(rt);
        manager.emit_state();
    };

    let collect_vec = req.position.to_vec3();

    // Step 1: Ensure bot is in the AFK area using `/warp afk` directly once inside BoxMining!
    let already_in_afk = bot.position().distance_to(collect_vec) < 300.0;

    if !already_in_afk {
        if is_at_hub(bot.position()) {
            let entered_cluster =
                ensure_in_boxmining_cluster(&bot, &manager, &runner, session_id, true).await;
            if !entered_cluster
                || !runner.is_session_valid(&bot, session_id)
                || runner.is_task_cancelled()
            {
                manager.log_acc(
                    &acc.id,
                    &acc.username,
                    "warn",
                    "Gom đồ: không vào được cụm BoxMining từ Hub — hủy phiên gom đồ.",
                );
                finish("online");
                return;
            }
        }

        let entered_afk = warp_to_afk_via_command(
            &bot,
            &manager,
            &runner,
            session_id,
            req.position,
            &acc.id,
            &acc.username,
            "Gom đồ",
            true,
        )
        .await;
        if !entered_afk {
            if runner.is_task_cancelled() || !runner.is_session_valid(&bot, session_id) {
                finish("online");
                return;
            }
            stop_pathfinding_clean(&bot).await;
            disable_sprint(&bot);
            manager.log_acc(
                &acc.id,
                &acc.username,
                "warn",
                "🛡️ Gom đồ: chưa vào được khu AFK bằng /warp afk — hủy vứt đồ và quay lại bãi cũ!",
            );
            return_bot_after_collect(
                bot,
                manager,
                runner,
                session_id,
                saved_boss_map,
                Some(req.position),
            )
            .await;
            return;
        }

        sleep(Duration::from_millis(600)).await;
        if !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled() {
            finish("online");
            return;
        }
    }

    // Step 2: Walk to the EXACT collection point (5037.56, 50, 4969.34) with up to 3 verified tries
    // STRICT ANTI-WRONG-DROP GATE: Bot MUST be physically AT the collection spot before dropping even 1 item!
    let mut arrived_at_collect = false;
    for move_try in 1..=3u8 {
        if !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled() {
            finish("online");
            return;
        }
        let p_now = bot.position();
        let h_now = ((p_now.x - collect_vec.x).powi(2) + (p_now.z - collect_vec.z).powi(2)).sqrt();
        let dy_now = (p_now.y - collect_vec.y).abs();
        if h_now <= 1.15 && dy_now <= 1.5 {
            arrived_at_collect = true;
            break;
        }
        manager.log_acc(
            &acc.id,
            &acc.username,
            "system",
            format!(
                "Gom đồ: di chuyển tới điểm gom đồ ({:.2}, {:.2}, {:.2}) (lượt {move_try}/3)...",
                req.position.x, req.position.y, req.position.z
            ),
        );
        let _ = navigate_to_coord(
            &bot,
            &manager,
            &runner,
            session_id,
            req.position,
            0.85,
            "điểm gom đồ",
        )
        .await;
        stop_pathfinding_clean(&bot).await;
        bot.walk(WalkDirection::None);
        disable_sprint(&bot);
        sleep(Duration::from_millis(280)).await;
        if !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled() {
            finish("online");
            return;
        }
        let p_after = bot.position();
        let h_after =
            ((p_after.x - collect_vec.x).powi(2) + (p_after.z - collect_vec.z).powi(2)).sqrt();
        let dy_after = (p_after.y - collect_vec.y).abs();
        if h_after <= 1.5 && dy_after <= 1.8 {
            arrived_at_collect = true;
            break;
        }
        sleep(Duration::from_millis(550)).await;
    }

    if !arrived_at_collect {
        let p_fail = bot.position();
        let h_fail =
            ((p_fail.x - collect_vec.x).powi(2) + (p_fail.z - collect_vec.z).powi(2)).sqrt();
        let dy_fail = (p_fail.y - collect_vec.y).abs();
        manager.log_acc(
            &acc.id,
            &acc.username,
            "warn",
            format!(
                "🛡️ Gom đồ: bot CHƯA đến đúng điểm gom đồ (còn cách {h_fail:.2}m, dY {dy_fail:.2}m tại {:.1}, {:.1}, {:.1}) — HỦY vứt đồ để tránh rơi đồ sai chỗ và quay lại vị trí cũ!",
                p_fail.x, p_fail.y, p_fail.z
            ),
        );
        return_bot_after_collect(
            bot,
            manager,
            runner,
            session_id,
            saved_boss_map,
            Some(req.position),
        )
        .await;
        return;
    }

    // Step 3: Face North (yaw 178.9 / pitch 8.1) and verify still at exact spot before dropping
    let _ = bot.set_direction(req.yaw, req.pitch);
    manager.log_acc(
        &acc.id,
        &acc.username,
        "system",
        format!("Gom đồ: đã đến đúng vị trí & xoay hướng Bắc ({:.1} / {:.1}), chuẩn bị thả vật phẩm...", req.yaw, req.pitch),
    );
    sleep(Duration::from_millis(500)).await;
    if !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled() {
        finish("online");
        return;
    }
    {
        let p_check = bot.position();
        let h_check =
            ((p_check.x - collect_vec.x).powi(2) + (p_check.z - collect_vec.z).powi(2)).sqrt();
        let dy_check = (p_check.y - collect_vec.y).abs();
        if h_check > 1.8 || dy_check > 2.0 {
            manager.log_acc(
                &acc.id,
                &acc.username,
                "warn",
                format!(
                    "🛡️ Gom đồ: bot bị lệch khỏi điểm gom đồ ({h_check:.2}m) ngay trước khi vứt — HỦY vứt đồ và quay lại bãi cũ!"
                ),
            );
            return_bot_after_collect(
                bot,
                manager,
                runner,
                session_id,
                saved_boss_map,
                Some(req.position),
            )
            .await;
            return;
        }
    }

    // Close any open container before starting
    let h = bot.get_inventory();
    if h.id() != 0 {
        h.close();
        sleep(Duration::from_millis(350)).await;
    }

    let mut dropped_keys: HashSet<String> = HashSet::new();
    let mut dropped_stacks: usize = 0;
    let mut dropped_items: i64 = 0;

    let slot_is_explicitly_selected = |source: &str, slot_num: usize| -> bool {
        req.selected_slots.iter().any(|s| {
            s.source.eq_ignore_ascii_case(source)
                && s.slot == slot_num
                && (s.account_id.is_empty() || s.account_id == acc.id)
        })
    };

    let has_inv_selected_slots = req.selected_slots.iter().any(|s| {
        s.source.eq_ignore_ascii_case("inventory")
            && (s.account_id.is_empty() || s.account_id == acc.id)
    });

    // Step 4: Drop from Main Inventory (slots 9..=35 ONLY — strictly exclude hotbar 36..=44 and tools)
    if req.drop_inventory || has_inv_selected_slots {
        if let Some(handle) = bot.open_inventory() {
            let main_slots: Vec<ItemStack> = bot
                .get_component::<Inventory>()
                .map(|inv| inv.inventory_menu.as_player().inventory.iter().take(27).cloned().collect())
                .unwrap_or_default();

            for (i, stack) in main_slots.iter().enumerate() {
                if !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled() {
                    break;
                }
                let slot_usize = 9 + i;
                if stack.is_empty() || is_tool_or_equipment(stack) {
                    continue;
                }

                let explicit = slot_is_explicitly_selected("inventory", slot_usize);
                let matched_by_item = if !explicit && (req.filter_mode != "selected" || !req.selected_items.is_empty()) {
                    if req.filter_mode == "selected" {
                        matches_collect_filter(stack, &req)
                    } else if req.drop_inventory {
                        matches_collect_filter(stack, &req)
                    } else {
                        None
                    }
                } else {
                    None
                };

                if !explicit && matched_by_item.is_none() {
                    continue;
                }
                if let Some(ref key) = matched_by_item
                    && req.drop_limit != "all"
                    && dropped_keys.contains(key)
                {
                    continue;
                }

                let slot = slot_usize as u16;
                if req.drop_limit == "one_item" {
                    handle.click(ThrowClick::Single { slot });
                    dropped_items += 1;
                } else {
                    handle.click(ThrowClick::All { slot });
                    dropped_items += stack.count() as i64;
                }
                dropped_stacks += 1;
                if let Some(key) = matched_by_item {
                    dropped_keys.insert(key);
                }
                sleep(Duration::from_millis(160)).await;
            }
            handle.close();
            sleep(Duration::from_millis(400)).await;
        }
    }

    // Step 5: Open PVs 1..=4 via `/pv {k}` and drop matching items (PV container slots ONLY)
    let mut pvs = req.pvs.clone();
    for s in &req.selected_slots {
        if (s.account_id.is_empty() || s.account_id == acc.id)
            && let Some(pv_str) = s.source.to_lowercase().strip_prefix("pv")
            && let Ok(n) = pv_str.parse::<u8>()
            && (1..=4).contains(&n)
        {
            pvs.push(n);
        }
    }
    pvs.retain(|&p| (1..=4).contains(&p));
    pvs.sort_unstable();
    pvs.dedup();

    for pv_num in pvs {
        if !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled() {
            break;
        }
        let pv_src = format!("pv{pv_num}");
        let pv_enabled_for_all = req.pvs.contains(&pv_num);

        let _ = bot.set_direction(req.yaw, req.pitch);
        let h = bot.get_inventory();
        if h.id() != 0 {
            h.close();
            sleep(Duration::from_millis(350)).await;
        }

        bot.ecs
            .lock()
            .entity_mut(bot.entity)
            .insert(WaitingForInventoryOpen);
        bot.chat(format!("/pv {pv_num}"));
        manager.log_acc(
            &acc.id,
            &acc.username,
            "system",
            format!("Gom đồ: đang mở /pv {pv_num}..."),
        );

        match bot.wait_for_container_open(Some(80)).await {
            Some(handle) => {
                sleep(Duration::from_millis(400)).await;
                let contents = handle.contents().unwrap_or_default();
                let mut pv_dropped = 0usize;
                for (slot_idx, stack) in contents.iter().enumerate() {
                    if !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled() {
                        break;
                    }
                    if stack.is_empty() || is_tool_or_equipment(stack) {
                        continue;
                    }
                    let explicit = slot_is_explicitly_selected(&pv_src, slot_idx);
                    let matched_by_item = if !explicit && pv_enabled_for_all && (req.filter_mode != "selected" || !req.selected_items.is_empty()) {
                        matches_collect_filter(stack, &req)
                    } else {
                        None
                    };
                    if !explicit && matched_by_item.is_none() {
                        continue;
                    }
                    if let Some(ref key) = matched_by_item
                        && req.drop_limit != "all"
                        && dropped_keys.contains(key)
                    {
                        continue;
                    }
                    let slot = slot_idx as u16;
                    if req.drop_limit == "one_item" {
                        handle.click(ThrowClick::Single { slot });
                        dropped_items += 1;
                    } else {
                        handle.click(ThrowClick::All { slot });
                        dropped_items += stack.count() as i64;
                    }
                    dropped_stacks += 1;
                    pv_dropped += 1;
                    if let Some(key) = matched_by_item {
                        dropped_keys.insert(key);
                    }
                    sleep(Duration::from_millis(160)).await;
                }
                handle.close();
                manager.log_acc(
                    &acc.id,
                    &acc.username,
                    "system",
                    format!("Gom đồ: đã thả {pv_dropped} ô từ /pv {pv_num}."),
                );
                sleep(Duration::from_millis(750)).await;
            }
            _ => {
                manager.log_acc(
                    &acc.id,
                    &acc.username,
                    "warn",
                    format!("Gom đồ: không mở được /pv {pv_num} (hết thời gian hoặc không có quyền)."),
                );
                sleep(Duration::from_millis(400)).await;
            }
        }
    }

    manager.log_acc(
        &acc.id,
        &acc.username,
        "success",
        format!(
            "Gom đồ hoàn tất: đã thả {dropped_items} vật phẩm ({dropped_stacks} ô) tại ({:.2}, {:.2}, {:.2}).",
            req.position.x, req.position.y, req.position.z
        ),
    );

    // Return DIRECTLY to previous map/spot WITHOUT dropping `dang_thuc_thi_vao_dao` early
    // so Watchdog never collides or causes random wandering!
    if runner.is_session_valid(&bot, session_id) {
        return_bot_after_collect(
            bot,
            manager,
            runner,
            session_id,
            saved_boss_map,
            Some(req.position),
        )
        .await;
    } else {
        finish("online");
    }
}

fn tool_tier_rank(item_id: &str) -> u8 {
    if item_id.starts_with("netherite_") {
        6
    } else if item_id.starts_with("diamond_") {
        5
    } else if item_id.starts_with("golden_") {
        4
    } else if item_id.starts_with("iron_") {
        3
    } else if item_id.starts_with("stone_") {
        2
    } else if item_id.starts_with("wooden_") {
        1
    } else {
        0
    }
}

fn is_mining_tool_id(item_id: &str) -> bool {
    item_id.ends_with("_pickaxe")
        || item_id.ends_with("_axe")
        || item_id.ends_with("_shovel")
        || item_id.ends_with("_hoe")
        || item_id == "shears"
}

fn tool_display_name(stack: &ItemStack) -> Option<String> {
    if stack.is_empty() {
        return None;
    }
    stack
        .get_component::<CustomName>()
        .map(|c| strip_mc_colors(&c.name.to_string()))
        .or_else(|| {
            stack
                .get_component::<ItemName>()
                .map(|c| strip_mc_colors(&c.name.to_string()))
        })
        .filter(|s| !s.is_empty())
        .or_else(|| Some(kind_path(stack.kind()).replace('_', " ")))
}

fn is_mining_tool_stack(stack: &ItemStack) -> bool {
    if stack.is_empty() {
        return false;
    }
    let id = kind_path(stack.kind());
    if is_mining_tool_id(&id) {
        return true;
    }
    if id.ends_with("_sword")
        || matches!(
            id.as_str(),
            "bow" | "crossbow" | "trident" | "mace" | "shield" | "fishing_rod"
        )
    {
        return false;
    }
    stack.get_component::<Tool>().is_some()
}

fn stack_matches_tool_suffix(stack: &ItemStack, suf: &str) -> bool {
    if stack.is_empty() {
        return false;
    }
    let id = kind_path(stack.kind());
    if id.ends_with(suf) || id == suf {
        return true;
    }
    if !is_mining_tool_stack(stack) {
        return false;
    }
    if let Some(name) = tool_display_name(stack) {
        let lc = name.to_lowercase();
        return match suf {
            "_pickaxe" => lc.contains("pickaxe") || lc.contains("cúp") || lc.contains("cup "),
            "_axe" => {
                (lc.contains("axe") && !lc.contains("pickaxe"))
                    || lc.contains("rìu")
                    || lc.contains("riu ")
            }
            "_shovel" => lc.contains("shovel") || lc.contains("xẻng") || lc.contains("xeng"),
            "_hoe" => lc.contains("hoe") || lc.contains("cuốc") || lc.contains("cuoc"),
            "shears" => lc.contains("shears") || lc.contains("kéo") || lc.contains("keo "),
            _ => false,
        };
    }
    false
}

fn mining_tool_score(stack: &ItemStack) -> u16 {
    if !is_mining_tool_stack(stack) {
        return 0;
    }
    let id = kind_path(stack.kind());
    let tier = tool_tier_rank(&id) as u16;
    let comp_bonus = if stack.get_component::<Tool>().is_some() { 10 } else { 0 };
    let custom_bonus = if stack.get_component::<CustomName>().is_some() { 5 } else { 0 };
    let kind_priority = if id.ends_with("_pickaxe") {
        5
    } else if id.ends_with("_axe") {
        4
    } else if id.ends_with("_shovel") {
        3
    } else if id.ends_with("_hoe") {
        2
    } else {
        1
    };
    100 + tier * 10 + comp_bonus + custom_bonus + kind_priority
}

fn preferred_tool_suffix_for_block(raw_block_id: &str) -> Option<&'static str> {
    let block_id = raw_block_id.strip_prefix("minecraft:").unwrap_or(raw_block_id);

    // 1. Concrete powder is shovel, while hardened concrete is pickaxe
    if block_id.contains("concrete_powder") {
        return Some("_shovel");
    }

    // 2. Pickaxe blocks (check BEFORE sand/moss/mud so sandstone, mossy_stone, mud_bricks match pickaxe!)
    if block_id.contains("sandstone")
        || block_id.contains("mossy_")
        || block_id.contains("mud_brick")
        || block_id.contains("packed_mud")
        || block_id.contains("stone")
        || block_id.contains("ore")
        || block_id.contains("deepslate")
        || block_id.contains("obsidian")
        || block_id.contains("brick")
        || block_id.contains("terracotta")
        || block_id.contains("glazed")
        || block_id.contains("concrete")
        || block_id.contains("prismarine")
        || block_id.contains("basalt")
        || block_id.contains("granite")
        || block_id.contains("diorite")
        || block_id.contains("andesite")
        || block_id.contains("netherrack")
        || block_id.contains("nylium")
        || block_id.contains("quartz")
        || block_id.contains("iron_block")
        || block_id.contains("gold_block")
        || block_id.contains("diamond_block")
        || block_id.contains("emerald_block")
        || block_id.contains("raw_iron")
        || block_id.contains("raw_gold")
        || block_id.contains("raw_copper")
        || block_id.contains("copper")
        || block_id.contains("amethyst")
        || block_id.contains("ice")
        || block_id.contains("tuff")
        || block_id.contains("calcite")
        || block_id.contains("dripstone")
        || block_id.contains("purpur")
        || block_id.contains("coal_block")
        || block_id.contains("redstone_block")
        || block_id.contains("lapis_block")
        || block_id.contains("ancient_debris")
        || block_id.contains("netherite_block")
        || block_id.contains("gilded")
        || block_id.contains("glass")
        || block_id.contains("lantern")
        || block_id.contains("glowstone")
        || block_id.contains("magma")
        || block_id.contains("bone_block")
        || block_id.contains("coral")
        || block_id.contains("lamp")
        || block_id.contains("anvil")
        || block_id.contains("spawner")
        || block_id.contains("shulker")
        || block_id.contains("rail")
        || block_id.contains("hopper")
        || block_id.contains("cauldron")
        || block_id.contains("furnace")
        || block_id.contains("chain")
        || block_id.contains("bars")
        || block_id.contains("piston")
        || block_id.contains("observer")
        || block_id.contains("dispenser")
        || block_id.contains("dropper")
        || block_id.contains("enchanting_table")
        || block_id.contains("ender_chest")
        || block_id.contains("lodestone")
        || block_id.contains("respawn_anchor")
    {
        return Some("_pickaxe");
    }

    // 3. Shovel blocks
    if block_id.contains("sand")
        || block_id.contains("dirt")
        || block_id.contains("grass_block")
        || block_id.contains("gravel")
        || block_id.contains("clay")
        || block_id.contains("snow")
        || block_id.contains("mud")
        || block_id.contains("mycelium")
        || block_id.contains("podzol")
        || block_id.contains("farmland")
        || block_id.contains("soul_soil")
        || block_id.contains("dirt_path")
    {
        return Some("_shovel");
    }

    // 4. Hoe blocks (check BEFORE wood/oak so oak_leaves / azalea_leaves / wart_block match hoe!)
    if block_id.contains("leaves")
        || block_id.contains("hay")
        || block_id.contains("sponge")
        || block_id.contains("sculk")
        || block_id.contains("wart_block")
        || block_id.contains("moss")
        || block_id.contains("shroomlight")
        || block_id.contains("target")
        || block_id.contains("dried_kelp")
    {
        return Some("_hoe");
    }

    // 5. Shears blocks
    if block_id.contains("wool")
        || block_id.contains("cobweb")
        || block_id.contains("vine")
        || block_id.contains("glow_lichen")
    {
        return Some("shears");
    }

    // 6. Axe blocks (logs, planks, wood furniture/variants)
    if block_id.contains("log")
        || block_id.contains("wood")
        || block_id.contains("planks")
        || block_id.contains("stem")
        || block_id.contains("hyphae")
        || block_id.contains("bamboo")
        || block_id.contains("melon")
        || block_id.contains("pumpkin")
        || block_id.contains("barrel")
        || block_id.contains("bookshelf")
        || block_id.contains("fence")
        || block_id.contains("mangrove_roots")
        || block_id.contains("chest")
        || block_id.contains("crafting_table")
        || block_id.contains("ladder")
        || block_id.contains("sign")
        || block_id.contains("beehive")
        || block_id.contains("bee_nest")
        || block_id.contains("composter")
        || block_id.contains("lectern")
        || block_id.contains("loom")
        || block_id.contains("note_block")
        || block_id.contains("jukebox")
        || block_id.contains("campfire")
        || block_id.contains("scaffolding")
        || block_id.contains("jack_o_lantern")
        || block_id.starts_with("oak_")
        || block_id.starts_with("spruce_")
        || block_id.starts_with("birch_")
        || block_id.starts_with("jungle_")
        || block_id.starts_with("acacia_")
        || block_id.starts_with("dark_oak_")
        || block_id.starts_with("cherry_")
        || block_id.starts_with("mangrove_")
        || block_id.starts_with("pale_oak_")
        || block_id.starts_with("crimson_")
        || block_id.starts_with("warped_")
    {
        return Some("_axe");
    }

    None
}

/// Fast synchronous hotbar tool selector for `block_state` (used in Nuker per-block loop
/// and as hotbar fallback). Never selects an empty slot or non-tool item if any mining tool
/// exists in hotbar (0..=8).
fn select_best_tool_for_block(
    bot: &Client,
    block_state: azalea::block::BlockState,
) -> Option<String> {
    if block_state == azalea::block::BlockState::AIR {
        return None;
    }
    let inv = bot.get_component::<Inventory>()?;
    if inv.container_menu.is_some() {
        return None;
    }

    let preferred_suffix = {
        let bt = Box::<dyn azalea::block::BlockTrait>::from(block_state);
        preferred_tool_suffix_for_block(bt.id())
    };
    let player_inv = &inv.inventory_menu.as_player().inventory;

    let mut chosen_slot: Option<u8> = None;

    // 1. Prefer the highest-tier hotbar tool matching the exact required tool category
    if let Some(suf) = preferred_suffix {
        let mut best: Option<(u8, u16)> = None;
        for hb in 0..9u8 {
            if let Some(st) = player_inv.get(27 + hb as usize)
                && stack_matches_tool_suffix(st, suf)
            {
                let score = mining_tool_score(st);
                if best.is_none_or(|(_, s)| score > s) {
                    best = Some((hb, score));
                }
            }
        }
        if let Some((hb, _)) = best {
            chosen_slot = Some(hb);
        }
    }

    // 2. If block category was unknown, check Azalea's exact mine-progress ONLY when it picked a real mining tool
    if chosen_slot.is_none() {
        let az_best = bot.best_tool_in_hotbar_for_block(block_state);
        let az_hb = (az_best.index as u8).min(8);
        if let Some(st) = player_inv.get(27 + az_hb as usize)
            && is_mining_tool_stack(st)
        {
            chosen_slot = Some(az_hb);
        }
    }

    // 3. Fallback: pick the best mining tool in hotbar (never switch to bare hands / sword / food!)
    if chosen_slot.is_none() {
        let mut best_any: Option<(u8, u16)> = None;
        for hb in 0..9u8 {
            if let Some(st) = player_inv.get(27 + hb as usize) {
                let score = mining_tool_score(st);
                if score > 0 && best_any.is_none_or(|(_, s)| score > s) {
                    best_any = Some((hb, score));
                }
            }
        }
        if let Some((hb, _)) = best_any {
            chosen_slot = Some(hb);
        }
    }

    let hb = chosen_slot?;
    if bot.selected_hotbar_slot() != hb {
        bot.set_selected_hotbar_slot(hb);
    }

    player_inv.get(27 + hb as usize).and_then(tool_display_name)
}

/// Async version of Auto Tool: checks hotbar (0..=8) first, and if the required tool for
/// `block_state` is only in main inventory (9..=35), swaps it onto an empty/non-tool hotbar
/// slot automatically before selecting it.
async fn equip_best_tool_for_block(
    bot: &Client,
    block_state: azalea::block::BlockState,
) -> Option<(u8, String)> {
    if block_state == azalea::block::BlockState::AIR {
        return None;
    }

    let preferred_suffix = {
        let bt = Box::<dyn azalea::block::BlockTrait>::from(block_state);
        preferred_tool_suffix_for_block(bt.id())
    };

    // Check if we need to pull a matching tool from main inventory (9..=35)
    let swap_plan: Option<(usize, u8, String)> = {
        let inv = bot.get_component::<Inventory>()?;
        if inv.container_menu.is_some() {
            return None;
        }
        let player_inv = &inv.inventory_menu.as_player().inventory;

        if let Some(suf) = preferred_suffix {
            let has_in_hotbar = (0..9usize).any(|hb| {
                player_inv
                    .get(27 + hb)
                    .is_some_and(|st| stack_matches_tool_suffix(st, suf))
            });

            if !has_in_hotbar && inv.id == 0 {
                // Search main inventory (indices 0..27 -> container slots 9..36)
                let mut best_main: Option<(usize, u16, String)> = None;
                for main_idx in 0..27usize {
                    if let Some(st) = player_inv.get(main_idx)
                        && stack_matches_tool_suffix(st, suf)
                    {
                        let score = mining_tool_score(st);
                        if best_main.as_ref().is_none_or(|(_, s, _)| score > *s)
                            && let Some(name) = tool_display_name(st)
                        {
                            best_main = Some((9 + main_idx, score, name));
                        }
                    }
                }
                best_main.map(|(main_slot, _, name)| {
                    // Pick an empty hotbar slot first, else a non-tool/non-weapon slot, else slot 8
                    let target_hb = (0..9u8)
                        .find(|&hb| {
                            player_inv
                                .get(27 + hb as usize)
                                .is_some_and(|s| s.is_empty())
                        })
                        .or_else(|| {
                            (0..9u8).rev().find(|&hb| {
                                player_inv
                                    .get(27 + hb as usize)
                                    .is_some_and(|s| !is_tool_or_equipment(s))
                            })
                        })
                        .unwrap_or(8);
                    (main_slot, target_hb, name)
                })
            } else {
                None
            }
        } else {
            None
        }
    };

    if let Some((main_slot, target_hb, name)) = swap_plan {
        if let Some(handle) = bot.open_inventory() {
            handle.click(SwapClick {
                source_slot: main_slot as u16,
                target_slot: target_hb,
            });
            sleep(Duration::from_millis(120)).await;
            handle.close();
        }
        bot.set_selected_hotbar_slot(target_hb);
        return Some((target_hb, name));
    }

    let name = select_best_tool_for_block(bot, block_state)?;
    Some((bot.selected_hotbar_slot(), name))
}

/// Cycles to the next distinct mining tool in hotbar (used when LuckyVN explicitly replies
/// "Tool hiện tại không thể đào block này." for a custom block rule).
fn cycle_next_mining_tool_in_hotbar(bot: &Client) -> Option<(u8, String)> {
    let inv = bot.get_component::<Inventory>()?;
    if inv.container_menu.is_some() {
        return None;
    }
    let player_inv = &inv.inventory_menu.as_player().inventory;
    let cur = bot.selected_hotbar_slot().min(8);

    for offset in 1..=9u8 {
        let hb = (cur + offset) % 9;
        if let Some(st) = player_inv.get(27 + hb as usize)
            && is_mining_tool_stack(st)
        {
            if hb != cur {
                bot.set_selected_hotbar_slot(hb);
            }
            return tool_display_name(st).map(|name| (hb, name));
        }
    }
    None
}

/// Continuously watches the block beneath the bot in standard Mine (/autoclick) mode and
/// automatically switches to the best tool whenever the block type changes.
/// When `direct_mine_fallback` is true (server rejected `/autoclick` with "Bạn phải nhìn vào block autoclick"),
/// also mines the block directly underneath the bot at vanilla speed so regen/normal mine spots always farm!
/// Aims straight down at the block under the bot's feet WITHOUT turning horizontal `yaw`
/// whenever the bot is already standing directly above `bd` (sets `pitch = 89.9` only).
/// Only rotates `yaw` via `bot.look_at` if `bd` is horizontally offset from the bot's XZ block.
fn aim_straight_down_at_foot_block(bot: &Client, bd: Option<BlockPos>) {
    let pos = bot.position();
    let (yaw_now, _) = bot.direction();
    if let Some(bp) = bd {
        let same_xz = pos.x.floor() as i32 == bp.x && pos.z.floor() as i32 == bp.z;
        if same_xz {
            let _ = bot.set_direction(yaw_now, 89.9);
        } else {
            bot.look_at(Vec3::new(
                bp.x as f64 + 0.5,
                bp.y as f64 + 1.0,
                bp.z as f64 + 0.5,
            ));
        }
    } else {
        let _ = bot.set_direction(yaw_now, 89.9);
    }
}

fn start_mine_auto_tool_loop(
    bot: Client,
    manager: Arc<BotManager>,
    runner: Arc<AccountRunner>,
    session_id: u64,
    direct_mine_fallback: bool,
) {
    let mut rt = runner.inner.lock();
    if let Some(h) = rt.mine_tool_task.take() {
        h.abort();
    }

    let mgr = Arc::clone(&manager);
    let rnr = Arc::clone(&runner);
    let handle = tokio::spawn(async move {
        let mut last_block_id = String::new();
        let mut unchanged_checks: u32 = 0;
        loop {
            let delay_ms = if direct_mine_fallback {
                130
            } else if unchanged_checks >= 5 {
                1800
            } else {
                800
            };
            sleep(Duration::from_millis(delay_ms)).await;
            if !rnr.is_session_valid(&bot, session_id) {
                break;
            }
            let (in_mine_phase, override_active) = {
                let rt = rnr.inner.lock();
                (
                    rt.phase == "farming",
                    rt.tool_override_until.is_some_and(|t| Instant::now() < t),
                )
            };
            if !in_mine_phase {
                break;
            }
            let container_open = bot
                .get_component::<Inventory>()
                .is_some_and(|inv| inv.container_menu.is_some());
            if container_open {
                sleep(Duration::from_millis(350)).await;
                continue;
            }
            let Some(bd) = block_duoi_chan(&bot) else {
                continue;
            };
            // Keep crosshair aimed straight down at the block under feet without spinning yaw
            aim_straight_down_at_foot_block(&bot, Some(bd));

            let st_opt = {
                let world = bot.world();
                let res = world.read().get_block_state(bd);
                res
            };
            let Some(st) = st_opt else {
                continue;
            };
            let (bid, is_breakable) = {
                let bt = Box::<dyn azalea::block::BlockTrait>::from(st);
                (
                    bt.id().to_string(),
                    st != azalea::block::BlockState::AIR && bt.behavior().destroy_time >= 0.0,
                )
            };

            if mgr.get_settings().mine.auto_tool {
                let block_changed = bid != last_block_id;
                if block_changed {
                    last_block_id = bid.clone();
                    unchanged_checks = 0;
                    rnr.inner.lock().tool_override_until = None;
                }

                if is_breakable && (block_changed || (!override_active && unchanged_checks == 0)) {
                    if let Some((hb, tool_name)) = equip_best_tool_for_block(&bot, st).await {
                        let changed = {
                            let mut rt = rnr.inner.lock();
                            if rt.mine_tool_name.as_deref() != Some(tool_name.as_str()) {
                                rt.mine_tool_name = Some(tool_name.clone());
                                true
                            } else {
                                false
                            }
                        };
                        if changed {
                            if let Some(acc) = mgr.get_account(&rnr.account_id) {
                                mgr.log_acc(
                                    &acc.id,
                                    &acc.username,
                                    "system",
                                    format!(
                                        "Auto Tool: block [{bid}] -> đổi sang [{tool_name}] (ô #{}).",
                                        hb + 1
                                    ),
                                );
                            }
                            mgr.emit_state();
                        }
                    }
                } else {
                    unchanged_checks = unchanged_checks.saturating_add(1);
                }
            }

            // Direct fast packet-mining fallback when server refused /autoclick ("Bạn phải nhìn vào block autoclick")
            if direct_mine_fallback {
                if !is_breakable {
                    // Block is regenerating (bedrock/air) -> wait gently for respawn
                    sleep(Duration::from_millis(120)).await;
                    continue;
                }
                let _ = packet_mine_single_block(&bot, &rnr, session_id, bd, st, Direction::Up, true, 850).await;
            }
        }
    });

    rt.mine_tool_task = Some(handle);
}

/// Exact Minecraft 1.21 reach distance from `eye` to the nearest point on the 1x1x1 block AABB.
fn distance_eye_to_block_aabb(eye: Vec3, bp: BlockPos) -> f64 {
    let cx = eye.x.clamp(bp.x as f64, bp.x as f64 + 1.0);
    let cy = eye.y.clamp(bp.y as f64, bp.y as f64 + 1.0);
    let cz = eye.z.clamp(bp.z as f64, bp.z as f64 + 1.0);
    eye.distance_to(Vec3::new(cx, cy, cz))
}

/// Checks whether a block is exposed on at least one face toward `eye`, returning `(is_exposed, best_face)`.
fn best_exposed_face_for_block(
    world_guard: &azalea::world::Instance,
    eye: Vec3,
    bp: BlockPos,
) -> (bool, Direction) {
    let to_eye = eye - bp.center();
    let mut best_open: Option<(Direction, f64)> = None;
    for dir in [
        Direction::Up,
        Direction::Down,
        Direction::North,
        Direction::South,
        Direction::West,
        Direction::East,
    ] {
        let dot = to_eye.dot(dir.normal_vec3());
        if dot < -0.15 {
            continue;
        }
        let nb = bp + dir.normal();
        let open = world_guard
            .get_block_state(nb)
            .is_none_or(|s| s == azalea::block::BlockState::AIR || s.is_air());
        if open && best_open.is_none_or(|(_, bd)| dot > bd) {
            best_open = Some((dir, dot));
        }
    }
    if let Some((d, _)) = best_open {
        (true, d)
    } else {
        (false, Direction::nearest(to_eye))
    }
}

/// Sends a silent `ServerboundPlayerAction` with `BlockStatePredictionHandler` sequence tracking
/// and optional `SwingArmEvent`, WITHOUT rotating the bot's head (`LookDirection` stays untouched).
fn send_nuker_player_action(
    bot: &Client,
    action: PlayerActionKind,
    pos: BlockPos,
    direction: Direction,
    swing: bool,
) {
    let mut ecs = bot.ecs.lock();
    let seq = match action {
        PlayerActionKind::AbortDestroyBlock => 0,
        _ => ecs
            .get_mut::<BlockStatePredictionHandler>(bot.entity)
            .map(|mut h| h.start_predicting())
            .unwrap_or(0),
    };
    ecs.trigger(SendGamePacketEvent::new(
        bot.entity,
        ServerboundPlayerAction {
            action,
            pos,
            direction,
            seq,
        },
    ));
    if swing {
        ecs.trigger(SwingArmEvent { entity: bot.entity });
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PacketMineOutcome {
    Instamined,
    MultiTickBroken,
    Failed,
}

/// Breaks a single block in 360° silently (WITHOUT rotating the bot's head):
/// 1. Sends `StartDestroyBlock` + `SwingArm` directly to `(bp, face)`.
/// 2. Polls up to 115ms -> if already broken, returns `Instamined`!
/// 3. Otherwise sends `StopDestroyBlock` (Vanilla/Paper `hasDelayedDestroy`) and polls up to `poll_ms`.
/// 4. If `allow_slow_fallback == true` (proven mine block or initial discovery), runs silent
///    `bot.mine(bp)` (which ticks exact vanilla `mine_progress` WITHOUT rotating the head!)
///    so multi-tick or anti-cheat-gated blocks break 100% reliably!
async fn packet_mine_single_block(
    bot: &Client,
    runner: &AccountRunner,
    session_id: u64,
    bp: BlockPos,
    before_state: azalea::block::BlockState,
    face: Direction,
    allow_slow_fallback: bool,
    poll_ms: u64,
) -> PacketMineOutcome {
    if !runner.is_session_valid(bot, session_id) {
        return PacketMineOutcome::Failed;
    }

    send_nuker_player_action(bot, PlayerActionKind::StartDestroyBlock, bp, face, true);
    let insta_start = Instant::now();
    while insta_start.elapsed() < Duration::from_millis(115) {
        sleep(Duration::from_millis(25)).await;
        if !runner.is_session_valid(bot, session_id) {
            return PacketMineOutcome::Failed;
        }
        let broken_instantly = {
            let world = bot.world();
            world.read().get_block_state(bp) != Some(before_state)
        };
        if broken_instantly {
            return PacketMineOutcome::Instamined;
        }
    }

    // Trigger Vanilla/Paper `hasDelayedDestroy` so server breaks the block at real enchanted+Haste speed
    send_nuker_player_action(bot, PlayerActionKind::StopDestroyBlock, bp, face, false);
    let poll_start = Instant::now();
    let mut last_swing = Instant::now();
    while poll_start.elapsed() < Duration::from_millis(poll_ms) {
        sleep(Duration::from_millis(35)).await;
        if !runner.is_session_valid(bot, session_id) {
            return PacketMineOutcome::Failed;
        }
        let broken = {
            let world = bot.world();
            world.read().get_block_state(bp) != Some(before_state)
        };
        if broken {
            return PacketMineOutcome::MultiTickBroken;
        }
        if last_swing.elapsed() >= Duration::from_millis(150) {
            last_swing = Instant::now();
            bot.ecs.lock().trigger(SwingArmEvent { entity: bot.entity });
        }
    }

    if !allow_slow_fallback {
        send_nuker_player_action(bot, PlayerActionKind::AbortDestroyBlock, bp, face, false);
        return PacketMineOutcome::Failed;
    }

    // Silent fallback (Azalea's StartMiningBlockEvent { force: true } ticks vanilla mine_progress
    // WITHOUT rotating the bot's head!) for proven mine blocks that didn't break via early StopDestroyBlock.
    let slow_timeout = if poll_ms <= 500 {
        Duration::from_millis(1300)
    } else {
        Duration::from_secs(3)
    };
    let mine_res = tokio::time::timeout(slow_timeout, bot.mine(bp)).await;
    if mine_res.is_err() {
        bot.ecs
            .lock()
            .write_message(StopMiningBlockEvent { entity: bot.entity });
        send_nuker_player_action(bot, PlayerActionKind::AbortDestroyBlock, bp, face, false);
        return PacketMineOutcome::Failed;
    }
    sleep(Duration::from_millis(45)).await;
    if !runner.is_session_valid(bot, session_id) {
        return PacketMineOutcome::Failed;
    }
    let still_same = {
        let world = bot.world();
        world.read().get_block_state(bp) == Some(before_state)
    };
    if still_same {
        send_nuker_player_action(bot, PlayerActionKind::AbortDestroyBlock, bp, face, false);
        PacketMineOutcome::Failed
    } else {
        PacketMineOutcome::MultiTickBroken
    }
}

/// Selects the best hotbar tool for `block_state` and waits 1 tick (55ms) ONLY if the hotbar slot
/// actually changed so the server processes `SetCarriedItem` before `StartDestroyBlock`.
async fn ensure_nuker_tool_for_block(
    bot: &Client,
    runner: &AccountRunner,
    block_state: azalea::block::BlockState,
) {
    let prev_slot = bot.selected_hotbar_slot();
    if let Some(tool_name) = select_best_tool_for_block(bot, block_state) {
        let mut rt = runner.inner.lock();
        if rt.mine_tool_name.as_deref() != Some(tool_name.as_str()) {
            rt.mine_tool_name = Some(tool_name);
        }
    }
    if bot.selected_hotbar_slot() != prev_slot {
        sleep(Duration::from_millis(55)).await;
    }
}

/// Unblocks the 6 cardinal neighbors of a newly broken block so previously occluded inner blocks
/// immediately become eligible for mining again.
fn unblock_newly_exposed_neighbors(
    bp: BlockPos,
    sweep_unbreakable: &mut HashSet<BlockPos>,
    single_fail_strikes: &mut HashMap<BlockPos, (u8, Instant)>,
) {
    for dir in [
        Direction::Up,
        Direction::Down,
        Direction::North,
        Direction::South,
        Direction::West,
        Direction::East,
    ] {
        let nb = bp + dir.normal();
        sweep_unbreakable.remove(&nb);
        single_fail_strikes.remove(&nb);
    }
}

fn is_block_nuker_mineable(
    state: azalea::block::BlockState,
    filter_mode: &str,
    filter_list: &[String],
) -> bool {
    if state == azalea::block::BlockState::AIR {
        return false;
    }
    let bt = Box::<dyn azalea::block::BlockTrait>::from(state);
    if bt.behavior().destroy_time < 0.0 {
        return false;
    }
    let id = bt.id();
    // Never mine air, fluids, portals, unbreakables, or interactive utility/station blocks
    if matches!(
        id,
        "air"
            | "cave_air"
            | "void_air"
            | "light"
            | "water"
            | "lava"
            | "bubble_column"
            | "fire"
            | "soul_fire"
            | "barrier"
            | "bedrock"
            | "command_block"
            | "repeating_command_block"
            | "chain_command_block"
            | "structure_block"
            | "structure_void"
            | "jigsaw"
            | "end_portal"
            | "end_portal_frame"
            | "end_gateway"
            | "nether_portal"
            | "reinforced_deepslate"
            | "spawner"
            | "trial_spawner"
            | "vault"
            | "chest"
            | "trapped_chest"
            | "ender_chest"
            | "enchanting_table"
            | "anvil"
            | "chipped_anvil"
            | "damaged_anvil"
            | "smithing_table"
            | "crafting_table"
            | "beacon"
            | "lantern"
            | "soul_lantern"
            | "torch"
            | "wall_torch"
            | "soul_torch"
            | "soul_wall_torch"
            | "redstone_torch"
            | "redstone_wall_torch"
            | "ladder"
            | "scaffolding"
            | "short_grass"
            | "tall_grass"
            | "fern"
            | "large_fern"
            | "dead_bush"
            | "flower_pot"
            | "iron_bars"
            | "chain"
    ) || id.ends_with("_sign")
        || id.ends_with("_hanging_sign")
        || id.ends_with("_banner")
        || id.ends_with("_carpet")
        || id.ends_with("_fence")
        || id.ends_with("_fence_gate")
        || id.ends_with("_door")
        || id.ends_with("_trapdoor")
        || id.ends_with("_button")
        || id.ends_with("_pressure_plate")
        || id.ends_with("_bed")
    {
        return false;
    }

    if filter_list.is_empty() || filter_mode == "all" {
        return true;
    }
    let matched = filter_list.iter().any(|kw| id == kw || id.contains(kw.as_str()));
    match filter_mode {
        "whitelist" => matched,
        "blacklist" => !matched,
        _ => true,
    }
}

/// Cleanly disables server-side `/autoclick` (verifying chat confirmation so toggle never
/// desyncs!) and stops the auto-tool watcher before starting a Nuker sweep.
async fn stop_autoclick_for_nuker_return(
    bot: &Client,
    manager: &Arc<BotManager>,
    runner: &AccountRunner,
    session_id: u64,
    force_was_server_ac: Option<bool>,
) {
    let should_toggle_off = {
        let mut rt = runner.inner.lock();
        if let Some(h) = rt.mine_tool_task.take() {
            h.abort();
        }
        let was_server_ac = force_was_server_ac
            .unwrap_or_else(|| rt.autoclick_sent && !rt.autoclick_need_block);
        rt.autoclick_sent = false;
        rt.autoclick_confirmed_on = false;
        rt.autoclick_turned_off = false;
        rt.watching_autoclick_chat = was_server_ac;
        was_server_ac
    };
    if !should_toggle_off || !runner.is_session_valid(bot, session_id) {
        return;
    }

    let cmd = manager.get_settings().autoclick_command;
    for attempt in 1..=2 {
        {
            let mut rt = runner.inner.lock();
            rt.autoclick_confirmed_on = false;
            rt.autoclick_turned_off = false;
            rt.watching_autoclick_chat = true;
        }
        bot.chat(cmd.clone());
        let deadline = Instant::now() + Duration::from_millis(950);
        let mut turned_on_instead = false;
        while Instant::now() < deadline {
            sleep(Duration::from_millis(70)).await;
            if !runner.is_session_valid(bot, session_id) {
                runner.inner.lock().watching_autoclick_chat = false;
                return;
            }
            let (is_off, is_on) = {
                let rt = runner.inner.lock();
                (rt.autoclick_turned_off, rt.autoclick_confirmed_on)
            };
            if is_off {
                runner.inner.lock().watching_autoclick_chat = false;
                return;
            }
            if is_on {
                turned_on_instead = true;
                break;
            }
        }
        if turned_on_instead && attempt == 1 {
            sleep(Duration::from_millis(250)).await;
            continue;
        }
        break;
    }
    runner.inner.lock().watching_autoclick_chat = false;
}

/// Checks whether ANY mineable block in the full 360° sphere around the bot has spawned/refreshed:
/// 1) Checks ALL `known_mine_positions` (accumulated across rounds at this mine) ignoring
///    temporary `sweep_unbreakable` so any previously broken block that regrows triggers immediately!
/// 2) Scans the full 360° sphere around the bot's live position — any block whose ID is already in
///    `broken_block_ids` (proven real mine block!) triggers immediately, as does any non-protected
///    mineable block!
#[allow(clippy::too_many_arguments)]
fn has_nuker_blocks_refreshed(
    bot: &Client,
    nuker_coord: Coord,
    initial_foot: BlockPos,
    range: f64,
    filter_mode: &str,
    filter_list: &[String],
    known_mine_positions: &HashSet<BlockPos>,
    broken_block_ids: &HashSet<&'static str>,
    protected_blocks: &HashSet<BlockPos>,
    protected_block_ids: &HashSet<&'static str>,
) -> bool {
    let world = bot.world();
    let world_guard = world.read();

    let cur_pos = bot.position();
    let center = if ((cur_pos.x - nuker_coord.x).powi(2) + (cur_pos.z - nuker_coord.z).powi(2))
        .sqrt()
        <= 3.5
    {
        cur_pos
    } else {
        nuker_coord.to_vec3()
    };
    let eye = Vec3::new(center.x, center.y + 1.62, center.z);
    let cx = center.x.floor() as i32;
    let cy = center.y.floor() as i32;
    let cz = center.z.floor() as i32;
    let foot_y = (center.y - 0.05).floor() as i32;
    let target_foot = BlockPos::new(
        nuker_coord.x.floor() as i32,
        (nuker_coord.y - 0.05).floor() as i32,
        nuker_coord.z.floor() as i32,
    );
    let min_x = (center.x - 0.30).floor() as i32;
    let max_x = (center.x + 0.30).floor() as i32;
    let min_z = (center.z - 0.30).floor() as i32;
    let max_z = (center.z + 0.30).floor() as i32;
    let is_foot = |bp: BlockPos| {
        bp == initial_foot
            || bp == target_foot
            || (bp.y == foot_y && bp.x >= min_x && bp.x <= max_x && bp.z >= min_z && bp.z <= max_z)
    };

    // Priority 1: Check EVERY block position ever broken in this mine above ground (`bp.y > foot_y`)
    // — ignoring ground/underground blocks and protected foot blocks!
    for &bp in known_mine_positions {
        if bp.y <= foot_y || is_foot(bp) {
            continue;
        }
        if distance_eye_to_block_aabb(eye, bp) > range + 0.35 {
            continue;
        }
        if let Some(st) = world_guard.get_block_state(bp)
            && is_block_nuker_mineable(st, filter_mode, filter_list)
        {
            return true;
        }
    }

    // Priority 2: Scan only exposed blocks above ground (`dy >= 0`, `bp.y > foot_y`)
    let r_ceil = (range + 1.0).ceil() as i32;
    for dx in -r_ceil..=r_ceil {
        for dy in 0..=r_ceil {
            for dz in -r_ceil..=r_ceil {
                let bp = BlockPos::new(cx + dx, cy + dy, cz + dz);
                if bp.y <= foot_y || is_foot(bp) {
                    continue;
                }
                if distance_eye_to_block_aabb(eye, bp) > range {
                    continue;
                }
                if let Some(st) = world_guard.get_block_state(bp)
                    && is_block_nuker_mineable(st, filter_mode, filter_list)
                {
                    let bid = Box::<dyn azalea::block::BlockTrait>::from(st).id();
                    if protected_blocks.contains(&bp) {
                        continue;
                    }
                    if broken_block_ids.contains(bid) {
                        return true;
                    }
                    if !protected_block_ids.contains(bid) {
                        let (is_exposed, _) = best_exposed_face_for_block(&world_guard, eye, bp);
                        if is_exposed {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

/// Silent 360° Meteor-Client-style Nuker + Auto-Scan `/autoclick` Cycle:
/// 1. Navigates directly to the map's mine position (`map.mine_position`) and looks straight down
///    WITHOUT ever rotating the bot's head to another direction during Nuker!
/// 2. Ensures `/autoclick` is cleanly turned OFF before starting Nuker.
/// 3. Scans ALL blocks in a full 360° sphere using exact Minecraft 1.21 AABB reach,
///    excluding supporting block(s) directly under feet (`0.6x0.6` footprint + target foot block).
/// 4. Auto-detects mine block types vs decorative border types and clears every reachable block.
/// 5. Once the mine area around the bot is cleared, stays right on its standing block (no head
///    turn, no walking off pillar!), turns `/autoclick` ON for the block under feet, continuously
///    watches 360° + `known_mine_positions` + reset announcements, turns `/autoclick` OFF, and
///    repeats Nuker automatically on EVERY respawn!
fn start_mine_nuker(
    bot: Client,
    manager: Arc<BotManager>,
    runner: Arc<AccountRunner>,
    session_id: u64,
    was_server_ac_override: Option<bool>,
) {
    let was_server_ac_before = {
        let mut rt = runner.inner.lock();
        if let Some(h) = rt.nuker_task.take() {
            h.abort();
        }
        if let Some(h) = rt.mine_tool_task.take() {
            h.abort();
        }
        rt.watching_autoclick_chat = false;
        let prev_ac = was_server_ac_override
            .unwrap_or_else(|| rt.autoclick_sent && !rt.autoclick_need_block);
        rt.autoclick_sent = false;
        rt.nuker_mined_count = 0;
        rt.phase = "nuker".to_string();
        prev_ac
    };
    manager.emit_state();

    let mgr = Arc::clone(&manager);
    let rnr = Arc::clone(&runner);
    let handle = tokio::spawn(async move {
        if was_server_ac_before && rnr.is_session_valid(&bot, session_id) {
            stop_autoclick_for_nuker_return(&bot, &mgr, &rnr, session_id, Some(true)).await;
        }

        let mut total_mined_count: u64 = 0;
        let mut last_emit = Instant::now();
        // Persistent caches shared across ALL respawn sweeps at the same mine coord:
        let mut instamine_cache: HashMap<&'static str, bool> = HashMap::new();
        let mut broken_block_ids: HashSet<&'static str> = HashSet::new();
        let mut known_mine_positions: HashSet<BlockPos> = HashSet::new();
        // Distinct close (<=3.8m), exposed block positions that failed single-block mining for unproven types
        let mut id_fail_positions: HashMap<&'static str, HashSet<BlockPos>> = HashMap::new();
        // Decorative border block types (ONLY added after 3 distinct close exposed failures & 0 breaks)
        let mut protected_block_ids: HashSet<&'static str> = HashSet::new();
        // Per-block-id burst reliability stats `(ok, fail)` to auto-demote rate-limited/multi-tick types
        let mut burst_stats: HashMap<&'static str, (u32, u32)> = HashMap::new();
        let mut burst_disabled_ids: HashSet<&'static str> = HashSet::new();
        let mut cache_for_coord: Option<Coord> = None;
        let mut sweep_round: u64 = 0;

        loop {
            sweep_round += 1;
            if !rnr.is_session_valid(&bot, session_id) {
                return;
            }
            let Some(acc) = mgr.get_account(&rnr.account_id) else {
                return;
            };
            let map_cfg = mgr.get_map_for_account(&acc);
            let mine_init = mgr.get_settings().mine;
            let nuker_coord = map_cfg.mine_position;
            let target_vec = nuker_coord.to_vec3();

            if cache_for_coord != Some(nuker_coord) {
                instamine_cache.clear();
                broken_block_ids.clear();
                known_mine_positions.clear();
                id_fail_positions.clear();
                protected_block_ids.clear();
                burst_stats.clear();
                burst_disabled_ids.clear();
                cache_for_coord = Some(nuker_coord);
            }

            // Round 1: align tightly to `mine_position` (<= 0.45m) BEFORE breaking any blocks so
            // we never need to walk or rotate head sideways after Nuker finishes!
            // Round 2+: stay right where we stand (NO walking / NO head rotation!) unless displaced far.
            let cur_pos = bot.position();
            let cur_horiz =
                ((cur_pos.x - target_vec.x).powi(2) + (cur_pos.z - target_vec.z).powi(2)).sqrt();
            let cur_dy = (cur_pos.y - target_vec.y).abs();
            let need_initial_nav = if sweep_round == 1 {
                cur_horiz > 0.45 || cur_dy > 1.8
            } else {
                cur_horiz > 2.2 || cur_dy > 4.5
            };
            if need_initial_nav {
                rnr.set_phase("navigating");
                mgr.emit_state();
                mgr.log_acc(
                    &acc.id,
                    &acc.username,
                    "system",
                    format!(
                        "💥 Nuker [{}]: đang di chuyển tới vị trí mine ({:.2}, {:.2}, {:.2})...",
                        map_cfg.name, nuker_coord.x, nuker_coord.y, nuker_coord.z
                    ),
                );
                let nav_label = format!("vị trí mine {}", map_cfg.name);
                let allow_high_drop = reverse_portal_mine_route(&map_cfg).is_some();
                let nav_radius = if sweep_round == 1 { 0.45 } else { 0.85 };
                let _ = navigate_to_coord_opts(
                    &bot,
                    &mgr,
                    &rnr,
                    session_id,
                    nuker_coord,
                    nav_radius,
                    &nav_label,
                    allow_high_drop,
                )
                .await;

                if !rnr.is_session_valid(&bot, session_id) {
                    let mut rt = rnr.inner.lock();
                    rt.nuker_task = None;
                    if rt.phase == "nuker" || rt.phase == "navigating" {
                        rt.phase = "online".to_string();
                    }
                    drop(rt);
                    mgr.emit_state();
                    return;
                }

                let rem_pos = bot.position();
                let rem_horiz = ((rem_pos.x - target_vec.x).powi(2)
                    + (rem_pos.z - target_vec.z).powi(2))
                .sqrt();
                let rem_dy = (rem_pos.y - target_vec.y).abs();
                if rem_horiz > 12.0 {
                    mgr.log_acc(
                        &acc.id,
                        &acc.username,
                        "warn",
                        format!(
                            "💥 Nuker: bị lệch xa khỏi vị trí mine ({rem_horiz:.1}m) — tự động warp lại bãi!"
                        ),
                    );
                    let bot_w = bot.clone();
                    let mgr_w = Arc::clone(&mgr);
                    let rnr_w = Arc::clone(&rnr);
                    rnr.spawn_flow_task(async move {
                        warp_to_selected_map_and_resume(
                            bot_w,
                            mgr_w,
                            rnr_w,
                            session_id,
                            "Nuker bị lệch xa khỏi vị trí mine",
                        )
                        .await;
                    });
                    return;
                } else if rem_horiz > 2.2 || rem_dy > 2.5 {
                    // Never kill nuker_task on moderate displacement (e.g. mine reset pushed bot up):
                    // keep Nuker running right here!
                    mgr.log_acc(
                        &acc.id,
                        &acc.username,
                        "system",
                        format!(
                            "💥 Nuker [{}]: lệch nhẹ ({rem_horiz:.1}m / dY {rem_dy:.1}m) — tiếp tục Nuker tại chỗ!",
                            map_cfg.name
                        ),
                    );
                }
            }

            stop_pathfinding_clean(&bot).await;
            bot.walk(WalkDirection::None);
            disable_sprint(&bot);
            // Lock crosshair straight down at feet WITHOUT spinning yaw — Nuker mines 360°
            // purely via silent packets without ever turning the bot's face!
            aim_straight_down_at_foot_block(&bot, block_duoi_chan(&bot));

            rnr.set_phase("nuker");
            apply_bot_power_profile(
                &bot,
                &rnr,
                25,
                20,
                3u8.max(nuker_watch_min_view_dist(&acc, &map_cfg)),
            );
            mgr.emit_state();

            let start_pos = bot.position();
            let initial_foot = BlockPos::new(
                start_pos.x.floor() as i32,
                (start_pos.y - 0.05).floor() as i32,
                start_pos.z.floor() as i32,
            );
            let target_foot = BlockPos::new(
                nuker_coord.x.floor() as i32,
                (nuker_coord.y - 0.05).floor() as i32,
                nuker_coord.z.floor() as i32,
            );

            mgr.log_acc(
                &acc.id,
                &acc.username,
                "system",
                format!(
                    "💥 Nuker [{}] lượt #{sweep_round} tại ({:.1}, {:.1}, {:.1}) — chỉ đào block trên mặt đất (Y > {}), tầm {:.1}m, {} block/tick...",
                    map_cfg.name,
                    start_pos.x,
                    start_pos.y,
                    start_pos.z,
                    initial_foot.y,
                    mine_init.nuker_range.clamp(1.5, 5.5),
                    mine_init.nuker_max_blocks.clamp(1, 8)
                ),
            );

            // Per-sweep state (ALWAYS reset cleanly on every mine respawn so no real mine block
            // can EVER stay permanently skipped across resets!)
            let mut sweep_unbreakable: HashSet<BlockPos> = HashSet::new();
            let mut force_single_blocks: HashSet<BlockPos> = HashSet::new();
            let mut single_fail_strikes: HashMap<BlockPos, (u8, Instant)> = HashMap::new();
            let mut pending_burst: Vec<(BlockPos, azalea::block::BlockState, &'static str, Instant)> =
                Vec::new();
            let mut round_mined: u64 = 0;

            loop {
                if !rnr.is_session_valid(&bot, session_id) {
                    return;
                }

                // Pause gently if a container GUI (e.g. Auto-PV / Stats / Mastery) is open
                let has_open_gui = bot
                    .get_component::<Inventory>()
                    .is_some_and(|inv| inv.id != 0);
                if has_open_gui || rnr.inner.lock().dang_thuc_thi_vao_dao {
                    sleep(Duration::from_millis(250)).await;
                    continue;
                }

                // Resolve in-flight silent 360° burst packets against real server world state
                if !pending_burst.is_empty() {
                    let mut still_pending = Vec::with_capacity(pending_burst.len());
                    let mut newly_broken: Vec<BlockPos> = Vec::new();
                    {
                        let world = bot.world();
                        let world_guard = world.read();
                        for (pbp, pstate, pbid, sent_at) in pending_burst.drain(..) {
                            let cur = world_guard.get_block_state(pbp);
                            if cur != Some(pstate) {
                                round_mined += 1;
                                total_mined_count += 1;
                                known_mine_positions.insert(pbp);
                                broken_block_ids.insert(pbid);
                                protected_block_ids.remove(pbid);
                                id_fail_positions.remove(pbid);
                                sweep_unbreakable.remove(&pbp);
                                force_single_blocks.remove(&pbp);
                                single_fail_strikes.remove(&pbp);
                                let st_entry = burst_stats.entry(pbid).or_insert((0, 0));
                                st_entry.0 = st_entry.0.saturating_add(1);
                                newly_broken.push(pbp);
                            } else if sent_at.elapsed() >= Duration::from_millis(450) {
                                // NEVER ban a block just because a burst dropped it!
                                // Queue it for dedicated 1-by-1 verified packet mining instead.
                                force_single_blocks.insert(pbp);
                                let st_entry = burst_stats.entry(pbid).or_insert((0, 0));
                                st_entry.1 = st_entry.1.saturating_add(1);
                                // Auto-demote block type from burst if server drops >33% of bursts
                                if st_entry.1 >= 3 && st_entry.1.saturating_mul(2) > st_entry.0 {
                                    burst_disabled_ids.insert(pbid);
                                    instamine_cache.insert(pbid, false);
                                }
                            } else {
                                still_pending.push((pbp, pstate, pbid, sent_at));
                            }
                        }
                    }
                    pending_burst = still_pending;
                    for bbp in newly_broken {
                        unblock_newly_exposed_neighbors(
                            bbp,
                            &mut sweep_unbreakable,
                            &mut single_fail_strikes,
                        );
                    }
                    if round_mined > 0 {
                        rnr.inner.lock().nuker_mined_count = total_mined_count;
                        if last_emit.elapsed() >= Duration::from_millis(450) {
                            last_emit = Instant::now();
                            mgr.emit_state();
                        }
                    }
                }

                let mine_cfg = mgr.get_settings().mine;
                let range = mine_cfg.nuker_range.clamp(1.5, 5.5);
                let max_blocks = mine_cfg.nuker_max_blocks.clamp(1, 8) as usize;
                let tick_delay_ms = mine_cfg.nuker_delay_ms.clamp(25, 2000);
                let r_ceil = (range + 1.0).ceil() as i32;
                let filter_list: Vec<String> = mine_cfg
                    .nuker_filter_blocks
                    .split([',', ';', '\n'])
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !s.is_empty())
                    .collect();

                let pos = bot.position();
                let eye = Vec3::new(pos.x, pos.y + 1.62, pos.z);
                let foot_y = (pos.y - 0.05).floor() as i32;
                let cur_foot = BlockPos::new(
                    pos.x.floor() as i32,
                    foot_y,
                    pos.z.floor() as i32,
                );
                // Strictly exclude every supporting block directly beneath the bot's 0.6x0.6 foot
                // footprint AND the standing block at `mine_position` so Nuker NEVER destroys it!
                let is_under_feet = |bp: BlockPos| -> bool {
                    if bp == cur_foot || bp == initial_foot || bp == target_foot {
                        return true;
                    }
                    if bp.y == foot_y {
                        let min_x = (pos.x - 0.30).floor() as i32;
                        let max_x = (pos.x + 0.30).floor() as i32;
                        let min_z = (pos.z - 0.30).floor() as i32;
                        let max_z = (pos.z + 0.30).floor() as i32;
                        if bp.x >= min_x && bp.x <= max_x && bp.z >= min_z && bp.z <= max_z {
                            return true;
                        }
                    }
                    false
                };

                // Full 360° scan using exact Minecraft 1.21 AABB reach (completely independent of head direction!)
                let (mut candidates, has_cooling_retry): (
                    Vec<(BlockPos, azalea::block::BlockState, &'static str, f64, bool, Direction)>,
                    bool,
                ) = {
                    let world = bot.world();
                    let world_guard = world.read();
                    let cx = pos.x.floor() as i32;
                    let cy = pos.y.floor() as i32;
                    let cz = pos.z.floor() as i32;

                    let mut list = Vec::new();
                    let mut cooling = false;
                    for dx in -r_ceil..=r_ceil {
                        for dy in 0..=r_ceil {
                            for dz in -r_ceil..=r_ceil {
                                let bp = BlockPos::new(cx + dx, cy + dy, cz + dz);
                                if bp.y <= foot_y
                                    || is_under_feet(bp)
                                    || sweep_unbreakable.contains(&bp)
                                    || pending_burst.iter().any(|(p, _, _, _)| *p == bp)
                                {
                                    continue;
                                }
                                if let Some(&(cnt, at)) = single_fail_strikes.get(&bp) {
                                    if cnt >= 2 {
                                        continue;
                                    }
                                    if at.elapsed() < Duration::from_millis(320) {
                                        cooling = true;
                                        continue;
                                    }
                                }
                                let dist = distance_eye_to_block_aabb(eye, bp);
                                if dist > range {
                                    continue;
                                }
                                let Some(st) = world_guard.get_block_state(bp) else {
                                    continue;
                                };
                                if !is_block_nuker_mineable(
                                    st,
                                    &mine_cfg.nuker_filter_mode,
                                    &filter_list,
                                ) {
                                    continue;
                                }
                                let bid = Box::<dyn azalea::block::BlockTrait>::from(st).id();
                                if protected_block_ids.contains(bid) {
                                    continue;
                                }
                                let (is_exposed, face) =
                                    best_exposed_face_for_block(&world_guard, eye, bp);
                                if !broken_block_ids.contains(bid) && !is_exposed {
                                    continue;
                                }
                                list.push((bp, st, bid, dist, is_exposed, face));
                            }
                        }
                    }
                    (list, cooling)
                };

                if candidates.is_empty() {
                    if !pending_burst.is_empty() || has_cooling_retry {
                        sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                    // Every reachable surrounding block in 360° has been cleared (or mine is empty)!
                    break;
                }

                // SMART 360° PRIORITY SORT:
                // - Tier 0: Block types ALREADY PROVEN BREAKABLE in this mine (`broken_block_ids`) —
                //   clears 100% of every real mine block in 360° without touching decorative borders!
                // - Tier 1+: Untested / least-failed block types in round-robin (`id_fail_positions` count)
                //   testing exposed & close blocks first so every mine block type (e.g. both oak_wood &
                //   stripped_oak_wood) is discovered immediately!
                let tier_of = |bid: &'static str| -> usize {
                    if broken_block_ids.contains(bid) {
                        0
                    } else {
                        1 + id_fail_positions.get(bid).map_or(0, |s| s.len())
                    }
                };
                match mine_cfg.nuker_sort_mode.as_str() {
                    "top_down" => {
                        candidates.sort_by(|a, b| {
                            tier_of(a.2)
                                .cmp(&tier_of(b.2))
                                .then_with(|| b.4.cmp(&a.4))
                                .then_with(|| b.0.y.cmp(&a.0.y))
                                .then_with(|| a.3.total_cmp(&b.3))
                        });
                    }
                    "furthest" => {
                        candidates.sort_by(|a, b| {
                            tier_of(a.2)
                                .cmp(&tier_of(b.2))
                                .then_with(|| b.4.cmp(&a.4))
                                .then_with(|| b.3.total_cmp(&a.3))
                        });
                    }
                    _ => {
                        candidates.sort_by(|a, b| {
                            tier_of(a.2)
                                .cmp(&tier_of(b.2))
                                .then_with(|| b.4.cmp(&a.4))
                                .then_with(|| a.3.total_cmp(&b.3))
                        });
                    }
                }

                let (first_bp, first_st, first_bid, first_dist, first_exposed, first_face) =
                    candidates[0];
                let can_burst_first = instamine_cache.get(first_bid) == Some(&true)
                    && !burst_disabled_ids.contains(first_bid)
                    && !force_single_blocks.contains(&first_bp);

                if can_burst_first {
                    // SILENT 360° INSTAMINE BURST (NO MovePlayerRot, NO head spin, NO StopDestroyBlock conflict!)
                    if pending_burst.len() >= max_blocks * 2 {
                        sleep(Duration::from_millis(45)).await;
                        continue;
                    }
                    if mine_cfg.auto_tool {
                        ensure_nuker_tool_for_block(&bot, &rnr, first_st).await;
                        if !rnr.is_session_valid(&bot, session_id) {
                            return;
                        }
                    }
                    let first_tool_suf = preferred_tool_suffix_for_block(first_bid);
                    let mut burst_count = 0usize;
                    for (bp, st, bid, _, _, face) in candidates {
                        if burst_count >= max_blocks {
                            break;
                        }
                        if instamine_cache.get(bid) != Some(&true)
                            || burst_disabled_ids.contains(bid)
                            || force_single_blocks.contains(&bp)
                        {
                            continue;
                        }
                        // Keep all blocks in the same burst on the same tool so we never hit with wrong tool
                        if preferred_tool_suffix_for_block(bid) != first_tool_suf {
                            continue;
                        }
                        send_nuker_player_action(
                            &bot,
                            PlayerActionKind::StartDestroyBlock,
                            bp,
                            face,
                            true,
                        );
                        pending_burst.push((bp, st, bid, Instant::now()));
                        burst_count += 1;
                    }
                    sleep(Duration::from_millis(tick_delay_ms)).await;
                } else {
                    // Wait for any prior burst to settle before verified single-block mining
                    if !pending_burst.is_empty() {
                        sleep(Duration::from_millis(45)).await;
                        continue;
                    }
                    if mine_cfg.auto_tool {
                        ensure_nuker_tool_for_block(&bot, &rnr, first_st).await;
                        if !rnr.is_session_valid(&bot, session_id) {
                            return;
                        }
                    }
                    let is_proven = broken_block_ids.contains(first_bid);
                    // Proven mine blocks ALWAYS get full slow fallback (bot.mine without head spin) so
                    // ZERO mine blocks are ever left floating! Unproven close blocks only get quick probe.
                    let allow_slow = is_proven
                        || (broken_block_ids.is_empty() && first_exposed && first_dist <= 3.8);
                    let poll_ms: u64 = if is_proven {
                        850
                    } else if broken_block_ids.is_empty() {
                        450
                    } else {
                        350
                    };
                    let outcome = packet_mine_single_block(
                        &bot,
                        &rnr,
                        session_id,
                        first_bp,
                        first_st,
                        first_face,
                        allow_slow,
                        poll_ms,
                    )
                    .await;

                    if !rnr.is_session_valid(&bot, session_id) {
                        return;
                    }

                    match outcome {
                        PacketMineOutcome::Instamined => {
                            if !burst_disabled_ids.contains(first_bid) {
                                instamine_cache.insert(first_bid, true);
                            }
                            broken_block_ids.insert(first_bid);
                            protected_block_ids.remove(first_bid);
                            id_fail_positions.remove(first_bid);
                            round_mined += 1;
                            total_mined_count += 1;
                            known_mine_positions.insert(first_bp);
                            sweep_unbreakable.remove(&first_bp);
                            force_single_blocks.remove(&first_bp);
                            single_fail_strikes.remove(&first_bp);
                            unblock_newly_exposed_neighbors(
                                first_bp,
                                &mut sweep_unbreakable,
                                &mut single_fail_strikes,
                            );
                            rnr.inner.lock().nuker_mined_count = total_mined_count;
                            if last_emit.elapsed() >= Duration::from_millis(450) {
                                last_emit = Instant::now();
                                mgr.emit_state();
                            }
                        }
                        PacketMineOutcome::MultiTickBroken => {
                            instamine_cache.insert(first_bid, false);
                            broken_block_ids.insert(first_bid);
                            protected_block_ids.remove(first_bid);
                            id_fail_positions.remove(first_bid);
                            round_mined += 1;
                            total_mined_count += 1;
                            known_mine_positions.insert(first_bp);
                            sweep_unbreakable.remove(&first_bp);
                            force_single_blocks.remove(&first_bp);
                            single_fail_strikes.remove(&first_bp);
                            unblock_newly_exposed_neighbors(
                                first_bp,
                                &mut sweep_unbreakable,
                                &mut single_fail_strikes,
                            );
                            rnr.inner.lock().nuker_mined_count = total_mined_count;
                            if last_emit.elapsed() >= Duration::from_millis(450) {
                                last_emit = Instant::now();
                                mgr.emit_state();
                            }
                            if mine_cfg.nuker_delay_ms > 50 {
                                sleep(Duration::from_millis(mine_cfg.nuker_delay_ms.min(2000))).await;
                            }
                        }
                        PacketMineOutcome::Failed => {
                            if !is_proven {
                                sweep_unbreakable.insert(first_bp);
                                // Only classify a block type as decorative after 3 distinct CLOSE (<=3.8m)
                                // EXPOSED blocks fail, so out-of-reach blocks never poison a real mine type!
                                if first_exposed && first_dist <= 3.8 {
                                    let fail_set = id_fail_positions.entry(first_bid).or_default();
                                    fail_set.insert(first_bp);
                                    if fail_set.len() >= 2 {
                                        protected_block_ids.insert(first_bid);
                                    }
                                }
                            } else {
                                let entry = single_fail_strikes
                                    .entry(first_bp)
                                    .or_insert((0, Instant::now()));
                                entry.0 = entry.0.saturating_add(1);
                                entry.1 = Instant::now();
                                if entry.0 >= 2 {
                                    // Skip for THIS sweep only (e.g. decorative border of same material or
                                    // past server reach) — automatically cleared on next respawn sweep!
                                    sweep_unbreakable.insert(first_bp);
                                    force_single_blocks.remove(&first_bp);
                                }
                            }
                        }
                    }
                }
            }

            if !rnr.is_session_valid(&bot, session_id) {
                return;
            }

            rnr.inner.lock().nuker_mined_count = total_mined_count;

            let end_acc = mgr.get_account(&rnr.account_id).unwrap_or_else(|| acc.clone());
            let end_map = mgr.get_map_for_account(&end_acc);

            // Clear any active Azalea mining state before starting /autoclick under feet
            bot.ecs
                .lock()
                .write_message(StopMiningBlockEvent { entity: bot.entity });
            sleep(Duration::from_millis(160)).await;
            if !rnr.is_session_valid(&bot, session_id) {
                return;
            }

            // Immediately resume auto-mining the block under feet (`/autoclick`) when mine is empty!
            // DO NOT walk or rotate head sideways if the bot is already standing near the mine spot
            // — otherwise walking after clearing surrounding blocks can step off the pillar!
            let default_coord = end_map.mine_position;
            let default_vec = default_coord.to_vec3();
            let cur_pos_end = bot.position();
            let horiz_to_default = ((cur_pos_end.x - default_vec.x).powi(2)
                + (cur_pos_end.z - default_vec.z).powi(2))
            .sqrt();
            let dy_to_default = (cur_pos_end.y - default_vec.y).abs();
            if horiz_to_default > 1.5 || dy_to_default > 2.2 {
                rnr.set_phase("navigating");
                mgr.emit_state();
                let nav_label = format!("vị trí đào {}", end_map.name);
                let allow_high_drop = reverse_portal_mine_route(&end_map).is_some();
                let _ = navigate_to_coord_opts(
                    &bot,
                    &mgr,
                    &rnr,
                    session_id,
                    default_coord,
                    0.85,
                    &nav_label,
                    allow_high_drop,
                )
                .await;
                if !rnr.is_session_valid(&bot, session_id) {
                    return;
                }
            }
            // Wait briefly if block under feet is temporarily air while settling
            for _ in 0..6 {
                if block_duoi_chan(&bot).is_some() {
                    break;
                }
                sleep(Duration::from_millis(90)).await;
                if !rnr.is_session_valid(&bot, session_id) {
                    return;
                }
            }
            // Keep aiming straight down at block under feet WITHOUT spinning yaw!
            aim_straight_down_at_foot_block(&bot, block_duoi_chan(&bot));
            mgr.log_acc(
                &acc.id,
                &acc.username,
                "success",
                if round_mined == 0 {
                    "💥 Không có block đào được phía trên mặt đất — tự động bật /autoclick block dưới chân!".to_string()
                } else {
                    format!(
                        "💥 Nuker đã đào hết {round_mined} block trên mặt đất — tự động bật /autoclick block dưới chân!"
                    )
                },
            );

            gui_autoclick_an_toan(&bot, &mgr, &rnr, session_id).await;
            if !rnr.is_session_valid(&bot, session_id) {
                return;
            }

            // One-shot Nuker trigger (when nuker_mode is OFF) stops here after resuming /autoclick.
            // Persistent Nuker mode (nuker_mode is ON) keeps scanning 360° until blocks respawn!
            let cur_after_ac = mgr.get_account(&rnr.account_id).unwrap_or_else(|| end_acc.clone());
            let cur_after_map = mgr.get_map_for_account(&cur_after_ac);
            if !cur_after_ac.nuker_mode || cur_after_map.mode != "mine" {
                rnr.inner.lock().nuker_task = None;
                mgr.emit_state();
                return;
            }

            let wait_vd = nuker_watch_min_view_dist(&cur_after_ac, &cur_after_map);
            let is_direct_ac = rnr.inner.lock().autoclick_need_block;
            apply_bot_power_profile(
                &bot,
                &rnr,
                if is_direct_ac { 20 } else { 10 },
                if is_direct_ac { 20 } else { 10 },
                wait_vd,
            );
            const NUKER_RECHECK_INTERVAL: Duration = Duration::from_secs(300);
            mgr.log_acc(
                &acc.id,
                &acc.username,
                "system",
                format!(
                    "⏳ Nuker [{}]: đang /autoclick block dưới chân — cứ mỗi 5 phút sẽ kiểm tra và tự Nuker lại nếu có block phía trên mặt đất.",
                    cur_after_map.name
                ),
            );

            let mut wait_started = Instant::now();
            // Brief settle window so /autoclick runs cleanly without rapid ON/OFF thrashing
            sleep(Duration::from_millis(1200)).await;
            loop {
                sleep(Duration::from_millis(1000)).await;
                if !rnr.is_session_valid(&bot, session_id) {
                    return;
                }

                let w_acc = mgr.get_account(&rnr.account_id).unwrap_or_else(|| cur_after_ac.clone());
                let w_map = mgr.get_map_for_account(&w_acc);
                let w_mine = mgr.get_settings().mine;
                if !w_acc.nuker_mode || w_map.mode != "mine" {
                    rnr.inner.lock().nuker_task = None;
                    mgr.emit_state();
                    return;
                }

                let (warping_busy, ac_currently_on) = {
                    let rt = rnr.inner.lock();
                    (rt.dang_thuc_thi_vao_dao, rt.autoclick_sent)
                };
                let has_open_gui = bot
                    .get_component::<Inventory>()
                    .is_some_and(|inv| inv.id != 0);
                if has_open_gui || warping_busy {
                    continue;
                }

                let watch_coord = w_map.mine_position;
                if watch_coord != nuker_coord {
                    known_mine_positions.clear();
                    sweep_unbreakable.clear();
                    protected_block_ids.clear();
                    id_fail_positions.clear();
                    broken_block_ids.clear();
                    burst_stats.clear();
                    burst_disabled_ids.clear();
                }

                // Self-healing: if server turned /autoclick OFF while waiting, re-enable /autoclick under feet!
                if !ac_currently_on {
                    sleep(Duration::from_millis(350)).await;
                    if !rnr.is_session_valid(&bot, session_id) || rnr.inner.lock().dang_thuc_thi_vao_dao {
                        continue;
                    }
                    gui_autoclick_an_toan(&bot, &mgr, &rnr, session_id).await;
                    continue;
                }

                // Every 5 minutes, check if any mineable block exists ABOVE ground before pausing /autoclick.
                if wait_started.elapsed() < NUKER_RECHECK_INTERVAL {
                    continue;
                }

                let cur_p = bot.position();
                let bot_bp = BlockPos::new(
                    cur_p.x.floor() as i32,
                    cur_p.y.floor() as i32,
                    cur_p.z.floor() as i32,
                );
                let watch_bp = watch_coord.to_block_pos();
                let watch_range = w_mine.nuker_range.clamp(1.5, 5.5);
                let filter_list: Vec<String> = w_mine
                    .nuker_filter_blocks
                    .split([',', ';', '\n'])
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !s.is_empty())
                    .collect();

                let mut has_blocks = false;
                if is_chunk_loaded_at(&bot, bot_bp) || is_chunk_loaded_at(&bot, watch_bp) {
                    if has_nuker_blocks_refreshed(
                        &bot,
                        watch_coord,
                        initial_foot,
                        watch_range,
                        &w_mine.nuker_filter_mode,
                        &filter_list,
                        &known_mine_positions,
                        &broken_block_ids,
                        &sweep_unbreakable,
                        &protected_block_ids,
                    ) {
                        sleep(Duration::from_millis(200)).await;
                        if rnr.is_session_valid(&bot, session_id)
                            && has_nuker_blocks_refreshed(
                                &bot,
                                watch_coord,
                                initial_foot,
                                watch_range,
                                &w_mine.nuker_filter_mode,
                                &filter_list,
                                &known_mine_positions,
                                &broken_block_ids,
                                &sweep_unbreakable,
                                &protected_block_ids,
                            )
                        {
                            has_blocks = true;
                        }
                    }
                }

                if has_blocks {
                    mgr.log_acc(
                        &acc.id,
                        &acc.username,
                        "system",
                        format!(
                            "🔄 Nuker [{}]: đủ 5 phút và phát hiện có block trên mặt đất — tự động tắt /autoclick và Nuker!",
                            w_map.name
                        ),
                    );
                    rnr.set_phase("nuker");
                    apply_bot_power_profile(
                        &bot,
                        &rnr,
                        25,
                        20,
                        3u8.max(nuker_watch_min_view_dist(&w_acc, &w_map)),
                    );
                    stop_autoclick_for_nuker_return(&bot, &mgr, &rnr, session_id, None).await;
                    break;
                }

                // No mineable blocks above ground yet -> keep /autoclick running on block under feet and wait another 5 minutes!
                mgr.log_acc(
                    &acc.id,
                    &acc.username,
                    "system",
                    format!(
                        "⏳ Nuker [{}]: đã đủ 5 phút nhưng chưa có block trên mặt đất — tiếp tục /autoclick block dưới chân.",
                        w_map.name
                    ),
                );
                wait_started = Instant::now();
            }
        }
    });

    runner.inner.lock().nuker_task = Some(handle);
    manager.emit_state();
}

async fn gui_autoclick_an_toan(
    bot: &Client,
    manager: &Arc<BotManager>,
    runner: &Arc<AccountRunner>,
    session_id: u64,
) {
    if !runner.is_session_valid(bot, session_id) {
        return;
    }
    let Some(acc) = manager.get_account(&runner.account_id) else {
        return;
    };
    let settings = manager.get_settings();
    let autoclick_cmd = settings.autoclick_command;

    // Make 100% sure all movement & pathfinding momentum has completely stopped BEFORE
    // sending /autoclick, otherwise LuckyVN immediately cancels /autoclick ("Bạn đã di chuyển")!
    stop_pathfinding_clean(bot).await;
    bot.walk(WalkDirection::None);
    disable_sprint(bot);
    {
        let mut last_p = bot.position();
        let mut still_since = Instant::now();
        let settle_deadline = Instant::now() + Duration::from_millis(1600);
        while Instant::now() < settle_deadline {
            sleep(Duration::from_millis(100)).await;
            if !runner.is_session_valid(bot, session_id) {
                return;
            }
            let cur_p = bot.position();
            if cur_p.distance_to(last_p) <= 0.005 {
                if still_since.elapsed() >= Duration::from_millis(350) {
                    break;
                }
            } else {
                last_p = cur_p;
                still_since = Instant::now();
            }
        }
    }

    {
        let mut rt = runner.inner.lock();
        rt.watching_autoclick_chat = true;
        rt.autoclick_confirmed_on = false;
        rt.autoclick_turned_off = false;
        rt.autoclick_need_block = false;
    }

    // Close any lingering GUI menu (e.g. from /warps teleport) so Auto Tool can read & switch hotbar cleanly
    if bot
        .get_component::<Inventory>()
        .is_some_and(|inv| inv.id != 0 || inv.container_menu.is_some())
    {
        bot.get_inventory().close();
        sleep(Duration::from_millis(180)).await;
    }

    let initial_bd = block_duoi_chan(bot);
    if let Some(bd) = initial_bd
        && settings.mine.auto_tool
    {
        let st_opt = {
            let world = bot.world();
            let res = world.read().get_block_state(bd);
            res
        };
        if let Some(st) = st_opt {
            let bid = Box::<dyn azalea::block::BlockTrait>::from(st)
                .id()
                .to_string();
            if let Some((hb, tool_name)) = equip_best_tool_for_block(bot, st).await {
                runner.inner.lock().mine_tool_name = Some(tool_name.clone());
                manager.log_acc(
                    &acc.id,
                    &acc.username,
                    "system",
                    format!(
                        "Auto Tool: block [{bid}] -> đã đổi sang [{tool_name}] (ô #{}).",
                        hb + 1
                    ),
                );
            } else {
                let diag = bot
                    .get_component::<Inventory>()
                    .map(|inv| {
                        let items: Vec<String> = inv
                            .inventory_menu
                            .as_player()
                            .inventory
                            .iter()
                            .skip(27)
                            .take(9)
                            .enumerate()
                            .filter_map(|(i, s)| {
                                if s.is_empty() {
                                    None
                                } else {
                                    Some(format!("#{}:{}", i + 1, kind_path(s.kind())))
                                }
                            })
                            .collect();
                        format!(
                            "menu_open={}, hotbar=[{}]",
                            inv.container_menu.is_some(),
                            items.join(", ")
                        )
                    })
                    .unwrap_or_else(|| "no_inv".to_string());
                manager.log_acc(
                    &acc.id,
                    &acc.username,
                    "warn",
                    format!("Auto Tool: không tìm thấy công cụ đào phù hợp cho block [{bid}] ({diag})."),
                );
            }
        }
    }

    // Aim dead-center at the top face of the block under the bot's feet (never off a 0.03m block edge)
    // and wait 320ms so the server receives the exact MovePlayerRot packet before /autoclick!
    let mut aim_bp = initial_bd;
    let map_cfg_now = manager.get_map_for_account(&acc);
    let dest_coord_now = effective_target_coord_for_phase(&acc, &map_cfg_now, "farming");
    let target_under_bp = BlockPos::new(
        dest_coord_now.x.floor() as i32,
        dest_coord_now.y.floor() as i32 - 1,
        dest_coord_now.z.floor() as i32,
    );

    aim_straight_down_at_foot_block(bot, aim_bp);
    sleep(Duration::from_millis(380)).await;
    if !runner.is_session_valid(bot, session_id) {
        runner.inner.lock().watching_autoclick_chat = false;
        return;
    }

    // Send /autoclick and confirm from server chat:
    // - Wait an extra 750ms after "Đã bật autoclick regen" so we ALWAYS catch any follow-up
    //   "Bạn phải nhìn vào block autoclick để bật." or "Bạn đã di chuyển, autoclick tự tắt" message!
    // - Auto-retry once if server toggled it OFF or if target_under_bp differs from initial_bd.
    let mut direct_mine_fallback = false;
    let mut ever_confirmed = false;
    for attempt in 1..=2 {
        {
            let mut rt = runner.inner.lock();
            rt.autoclick_confirmed_on = false;
            rt.autoclick_turned_off = false;
            rt.autoclick_need_block = false;
            rt.watching_autoclick_chat = true;
        }
        aim_straight_down_at_foot_block(bot, aim_bp);
        sleep(Duration::from_millis(120)).await;
        bot.chat(autoclick_cmd.clone());
        manager.log_acc(
            &acc.id,
            &acc.username,
            "system",
            if attempt == 1 {
                "Đã gửi /autoclick tại bãi đào.".to_string()
            } else {
                "Gửi lại /autoclick để đảm bảo đang BẬT...".to_string()
            },
        );

        let wait_deadline = Instant::now() + Duration::from_millis(2800);
        let mut saw_off = false;
        let mut saw_need_block = false;
        let mut saw_confirmed = false;
        let mut confirmed_at: Option<Instant> = None;
        while Instant::now() < wait_deadline {
            sleep(Duration::from_millis(110)).await;
            if !runner.is_session_valid(bot, session_id) {
                runner.inner.lock().watching_autoclick_chat = false;
                return;
            }
            let (confirmed, turned_off, need_block) = {
                let rt = runner.inner.lock();
                (
                    rt.autoclick_confirmed_on,
                    rt.autoclick_turned_off,
                    rt.autoclick_need_block,
                )
            };
            if need_block {
                saw_need_block = true;
                break;
            }
            if turned_off {
                saw_off = true;
                saw_confirmed = false;
                break;
            }
            if confirmed {
                saw_confirmed = true;
                let since = *confirmed_at.get_or_insert_with(Instant::now);
                if since.elapsed() >= Duration::from_millis(750) {
                    break;
                }
            }
        }
        if saw_confirmed {
            ever_confirmed = true;
        }
        if saw_off && attempt == 1 {
            sleep(Duration::from_millis(650)).await;
            continue;
        }
        if saw_need_block {
            if attempt == 1 && aim_bp != Some(target_under_bp) {
                // Bot stood slightly on the adjacent block edge -> aim directly at target block and retry once!
                aim_bp = Some(target_under_bp);
                bot.look_at(Vec3::new(
                    target_under_bp.x as f64 + 0.5,
                    target_under_bp.y as f64 + 1.0,
                    target_under_bp.z as f64 + 0.5,
                ));
                sleep(Duration::from_millis(450)).await;
                continue;
            }
            direct_mine_fallback = true;
        } else if !saw_confirmed && attempt == 1 {
            // No chat response received -> retry once before falling back to direct block mining
            sleep(Duration::from_millis(450)).await;
            continue;
        } else if !saw_confirmed && !ever_confirmed {
            direct_mine_fallback = true;
            runner.inner.lock().autoclick_need_block = true;
        }
        break;
    }

    let mut rt = runner.inner.lock();
    rt.watching_autoclick_chat = false;
    if rt.session_id == session_id && !runner.is_shutting_down() {
        rt.autoclick_sent = true;
        rt.phase = "farming".to_string();
        rt.thoi_gian_autoclick_cuoi = Instant::now();
        drop(rt);
        start_mine_auto_tool_loop(
            bot.clone(),
            Arc::clone(manager),
            Arc::clone(runner),
            session_id,
            direct_mine_fallback,
        );
        if direct_mine_fallback {
            manager.log_acc(
                &acc.id,
                &acc.username,
                "warn",
                "⛏ Server báo vị trí này không phải block autoclick — đã tự động bật chế độ đào trực tiếp block dưới chân!",
            );
        } else {
            manager.log_acc(&acc.id, &acc.username, "success", "Autoclick đã được kích hoạt.");
        }
        manager.emit_state();
    }
}

async fn di_den_vi_tri_dao(
    bot: &Client,
    manager: &Arc<BotManager>,
    runner: &Arc<AccountRunner>,
    session_id: u64,
) -> bool {
    let Some(acc) = manager.get_account(&runner.account_id) else {
        return false;
    };
    runner.set_phase("navigating");
    manager.emit_state();

    let map_cfg = manager.get_map_for_account(&acc);
    let dest_coord = effective_target_coord(&acc, &map_cfg);
    let dich = dest_coord.to_vec3();

    let khoang_cach = || -> f64 { bot.position().distance_to(dich) };
    let start_pos = bot.position();
    let start_dist = khoang_cach();

    // Hard anti-wandering guard: NEVER walk in main Hub, NEVER walk on Map 1 when selected map is
    // NOT Map 1, and NEVER attempt an impossible cross-map walk (> 600m)!
    if is_at_hub(start_pos)
        || (map_cfg.id != "map1" && map_cfg.mode != "lobby" && is_on_map1_spawn_platform(start_pos))
        || start_dist > 600.0
    {
        stop_pathfinding_clean(bot).await;
        manager.log_acc(
            &acc.id,
            &acc.username,
            "warn",
            format!(
                "🚫 Bot đang ở sai khu/Hub (tại {:.1}, {:.0}, {:.1} — cách đích {:.0}m) — hủy đi bộ linh tinh!",
                start_pos.x, start_pos.y, start_pos.z, start_dist
            ),
        );
        runner.set_phase("online");
        manager.emit_state();
        return false;
    }

    manager.log_acc(
        &acc.id,
        &acc.username,
        "system",
        format!(
            "Khoảng cách đến đích ({}): {:.1}m. Bắt đầu di chuyển bằng Azalea...",
            map_cfg.name,
            start_dist
        ),
    );

    let reverse_route = reverse_portal_mine_route(&map_cfg);
    let allow_high_drop = reverse_route.is_some();

    // Map 8 (and any reverse-portal map with a pre-drop ledge): walk to the designated cliff-drop
    // coordinate first BEFORE jumping down to the mine!
    if let Some(pre_drop) = reverse_route.and_then(|rr| rr.pre_drop_waypoint) {
        let cur_p = bot.position();
        let horiz_to_pre =
            ((cur_p.x - pre_drop.x).powi(2) + (cur_p.z - pre_drop.z).powi(2)).sqrt();
        let horiz_to_dest =
            ((cur_p.x - dest_coord.x).powi(2) + (cur_p.z - dest_coord.z).powi(2)).sqrt();
        if cur_p.y >= pre_drop.y - 6.0
            && cur_p.y > dest_coord.y + 15.0
            && horiz_to_pre > 2.5
            && horiz_to_dest > 15.0
        {
            manager.log_acc(
                &acc.id,
                &acc.username,
                "system",
                format!(
                    "🌀 [{}]: đi đến điểm nhảy ({:.2}, {:.2}, {:.2}) trước khi nhảy xuống bãi mine...",
                    map_cfg.name, pre_drop.x, pre_drop.y, pre_drop.z
                ),
            );
            let pre_label = format!("điểm nhảy {}", map_cfg.name);
            let _ = navigate_to_coord_opts(
                bot,
                manager,
                runner,
                session_id,
                pre_drop,
                1.5,
                &pre_label,
                false,
            )
            .await;
            if !runner.is_session_valid(bot, session_id) {
                return false;
            }
            let after_p = bot.position();
            let rem_horiz =
                ((after_p.x - pre_drop.x).powi(2) + (after_p.z - pre_drop.z).powi(2)).sqrt();
            let rem_dy = (after_p.y - pre_drop.y).abs();
            if rem_horiz > 2.5 || rem_dy > 3.0 {
                let _ = navigate_to_coord_opts(
                    bot,
                    manager,
                    runner,
                    session_id,
                    pre_drop,
                    1.5,
                    &pre_label,
                    true,
                )
                .await;
                if !runner.is_session_valid(bot, session_id) {
                    return false;
                }
            }
        }
    }

    for (i, wp) in map_cfg.waypoints.iter().enumerate() {
        if !runner.is_session_valid(bot, session_id) {
            return false;
        }
        manager.log_acc(
            &acc.id,
            &acc.username,
            "system",
            format!(
                "Đang di chuyển qua mốc trung gian {}/{}...",
                i + 1,
                map_cfg.waypoints.len()
            ),
        );

        let wp_label = format!("mốc {}/{}", i + 1, map_cfg.waypoints.len());
        let reached_wp = navigate_to_coord_opts(
            bot,
            manager,
            runner,
            session_id,
            *wp,
            2.0,
            &wp_label,
            allow_high_drop,
        )
        .await;
        if !reached_wp {
            manager.log_acc(
                &acc.id,
                &acc.username,
                "warn",
                format!(
                    "Bỏ qua mốc {} do vướng địa hình, tiếp tục hành trình...",
                    i + 1
                ),
            );
        }
    }

    if !runner.is_session_valid(bot, session_id) {
        return false;
    }

    manager.log_acc(
        &acc.id,
        &acc.username,
        "system",
        if allow_high_drop {
            "Bắt đầu dẫn đường Azalea (cho phép nhảy xuống vực & chống velocity) tới đúng tọa độ đích..."
        } else {
            "Bắt đầu dẫn đường chuẩn Azalea Pathfinder tới đúng tọa độ đích..."
        },
    );
    for attempt in 1..=2 {
        let gen_before = runner.nav_gen.load(Ordering::SeqCst);
        let arrived_exact = navigate_to_coord_opts(
            bot,
            manager,
            runner,
            session_id,
            dest_coord,
            0.85,
            &map_cfg.name,
            allow_high_drop,
        )
        .await;
        if !runner.is_session_valid(bot, session_id)
            || runner.nav_gen.load(Ordering::SeqCst) != gen_before + 1
        {
            return false;
        }
        let check_pos = bot.position();
        let check_horiz =
            ((check_pos.x - dich.x).powi(2) + (check_pos.z - dich.z).powi(2)).sqrt();
        let check_dy = (check_pos.y - dich.y).abs();
        if arrived_exact && check_horiz <= 1.25 && check_dy <= 1.5 {
            break;
        }
        if attempt == 1 {
            manager.log_acc(
                &acc.id,
                &acc.username,
                "warn",
                format!(
                    "Chưa vào đúng tọa độ đích (còn lệch {check_horiz:.2}m) — quét lại chunk và tiếp tục di chuyển..."
                ),
            );
            sleep(Duration::from_millis(600)).await;
        }
    }

    if !runner.is_session_valid(bot, session_id) {
        return false;
    }

    let final_pos = bot.position();
    let final_horiz =
        ((final_pos.x - dich.x).powi(2) + (final_pos.z - dich.z).powi(2)).sqrt();
    let final_dy = (final_pos.y - dich.y).abs();
    if final_horiz > 1.35 || final_dy > 1.6 {
        manager.log_acc(
            &acc.id,
            &acc.username,
            "warn",
            format!(
                "Chưa đến đúng tọa độ đích ({:.2}, {:.2}, {:.2}) — hiện tại ({:.2}, {:.2}, {:.2}), lệch {:.2}m!",
                dich.x, dich.y, dich.z, final_pos.x, final_pos.y, final_pos.z, final_horiz
            ),
        );
        runner.set_phase("online");
        manager.emit_state();
        return false;
    }

    manager.log_acc(
        &acc.id,
        &acc.username,
        "success",
        format!(
            "Đã đến vị trí đích ({:.2}, {:.2}, {:.2}) — vị trí hiện tại ({:.2}, {:.2}, {:.2}), lệch {:.2}m!",
            dich.x, dich.y, dich.z, final_pos.x, final_pos.y, final_pos.z, final_horiz
        ),
    );
    manager.emit_state();
    true
}

// ============================================================================
// FARM MODE (KILL AURA + AUTO STRONGEST WEAPON)
// ============================================================================

fn parse_lore_damage(lore: &Lore) -> f64 {
    let mut best = 0.0f64;
    for line in &lore.lines {
        let plain = strip_mc_colors(&line.to_string()).to_lowercase();
        if plain.contains("damage")
            || plain.contains("sát thương")
            || plain.contains("sat thuong")
            || plain.contains("attack")
        {
            let after = plain.split_once(':').map(|(_, r)| r).unwrap_or(&plain);
            let mut num_str = String::new();
            let mut started = false;
            for ch in after.chars() {
                if ch.is_ascii_digit() || ch == '.' {
                    num_str.push(ch);
                    started = true;
                } else if (ch == ',' || ch == '_') && started {
                    continue;
                } else if started {
                    break;
                }
            }
            if let Ok(v) = num_str.parse::<f64>()
                && v > best
            {
                best = v;
            }
        }
    }
    best
}

fn weapon_strength_score(stack: &ItemStack) -> f64 {
    if stack.is_empty() {
        return 0.0;
    }
    let id_str = kind_path(stack.kind());
    let id = id_str.as_str();

    let vanilla_base = match id {
        "netherite_sword" => 8.5,
        "diamond_sword" => 7.5,
        "iron_sword" => 6.5,
        "stone_sword" => 5.5,
        "golden_sword" => 4.5,
        "wooden_sword" => 4.5,
        "trident" => 9.0,
        "mace" => 8.0,
        "netherite_axe" => 8.2,
        "diamond_axe" => 7.2,
        "iron_axe" => 6.2,
        "stone_axe" => 5.2,
        "golden_axe" => 4.2,
        "wooden_axe" => 4.2,
        "netherite_pickaxe" => 3.5,
        "diamond_pickaxe" => 3.0,
        "iron_pickaxe" => 2.5,
        "stone_pickaxe" => 2.0,
        "golden_pickaxe" => 1.5,
        "wooden_pickaxe" => 1.5,
        "netherite_shovel" => 3.2,
        "diamond_shovel" => 2.8,
        _ => 0.0,
    };

    let lore_dmg = stack
        .get_component::<Lore>()
        .map(|l| parse_lore_damage(&l))
        .unwrap_or(0.0);
    let is_weapon_comp = stack.get_component::<Weapon>().is_some();

    if lore_dmg > 0.0 {
        // Custom RPG damage (e.g. Damage: +86000) dominates over vanilla tiers
        lore_dmg * 100.0 + vanilla_base + if is_weapon_comp { 2.0 } else { 0.0 }
    } else if vanilla_base > 0.0 {
        vanilla_base
    } else if is_weapon_comp {
        3.0
    } else {
        0.0
    }
}

async fn equip_strongest_weapon(bot: &Client) -> Option<String> {
    let (best_score, best_hotbar, best_main_slot, best_name) = {
        let inv = bot.get_component::<Inventory>()?;
        if inv.id != 0 {
            return None;
        }
        let player = inv.inventory_menu.as_player();

        let mut best_score = 0.0f64;
        let mut best_hotbar: Option<u8> = None;
        let mut best_main_slot: Option<usize> = None;
        let mut best_name: Option<String> = None;

        let label_for = |stack: &ItemStack| -> String {
            stack
                .get_component::<CustomName>()
                .map(|c| strip_mc_colors(&c.name.to_string()))
                .or_else(|| {
                    stack
                        .get_component::<ItemName>()
                        .map(|c| strip_mc_colors(&c.name.to_string()))
                })
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| kind_path(stack.kind()).replace('_', " "))
        };

        for (hb_idx, stack) in player.inventory.iter().skip(27).take(9).enumerate() {
            let score = weapon_strength_score(stack);
            if score > best_score {
                best_score = score;
                best_hotbar = Some(hb_idx as u8);
                best_main_slot = None;
                best_name = Some(label_for(stack));
            }
        }

        for (main_idx, stack) in player.inventory.iter().take(27).enumerate() {
            let score = weapon_strength_score(stack);
            if score > best_score {
                best_score = score;
                best_hotbar = None;
                best_main_slot = Some(9 + main_idx);
                best_name = Some(label_for(stack));
            }
        }

        (best_score, best_hotbar, best_main_slot, best_name)
    };

    if best_score <= 0.0 {
        return None;
    }

    if let Some(hb_slot) = best_hotbar {
        if bot.selected_hotbar_slot() != hb_slot {
            bot.set_selected_hotbar_slot(hb_slot);
        }
        return best_name;
    }

    if let Some(main_slot) = best_main_slot {
        let target_hb = bot.selected_hotbar_slot().min(8);
        if let Some(handle) = bot.open_inventory() {
            handle.click(SwapClick {
                source_slot: main_slot as u16,
                target_slot: target_hb,
            });
            sleep(Duration::from_millis(120)).await;
            handle.close();
        }
        bot.set_selected_hotbar_slot(target_hb);
        return best_name;
    }

    None
}

#[derive(Clone, Debug)]
struct NearbyEntity {
    entity: azalea::ecs::entity::Entity,
    pos: Vec3,
    dist: f64,
    kind: String,
    custom_name: String,
    hp: f32,
    is_monster: bool,
    is_dead: bool,
    is_player: bool,
    player_name: String,
    in_tab_list: bool,
}

fn is_valid_farm_target(
    ent: &NearbyEntity,
    bot_entity: azalea::ecs::entity::Entity,
    farm: &FarmSettings,
    custom_keywords: &[String],
    own_usernames: &HashSet<String>,
) -> Option<(f64, f32)> {
    if ent.entity == bot_entity || ent.is_dead || ent.hp <= 0.0 {
        return None;
    }

    let kind_name = ent.kind.as_str();
    let allow_players = farm.attack_players || farm.target_mode == "players_only";

    if ent.is_player || kind_name == "player" {
        if !allow_players {
            return None;
        }
        // Filter out Citizens / server NPCs & fake entities not present in live TabList
        if !ent.in_tab_list || ent.player_name.is_empty() {
            return None;
        }
        if !ent
            .player_name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
        {
            return None;
        }
        let player_lc = ent.player_name.to_lowercase();
        if farm.ignore_own_accounts && own_usernames.contains(&player_lc) {
            return None;
        }
        if farm.target_mode == "custom" && !custom_keywords.is_empty() {
            let matched = custom_keywords.iter().any(|kw| {
                player_lc.contains(kw)
                    || kw == "player"
                    || (!ent.custom_name.is_empty() && ent.custom_name.contains(kw))
            });
            if !matched {
                return None;
            }
        }
        return Some((ent.dist, ent.hp));
    }

    if farm.target_mode == "players_only" {
        return None;
    }

    // Always exclude non-mob / NPC / utility entities
    if matches!(
        kind_name,
        "player"
            | "armor_stand"
            | "villager"
            | "wandering_trader"
            | "interaction"
            | "item"
            | "experience_orb"
            | "item_frame"
            | "glow_item_frame"
            | "painting"
            | "leash_knot"
            | "marker"
            | "text_display"
            | "item_display"
            | "block_display"
    ) {
        return None;
    }

    match farm.target_mode.as_str() {
        "hostile" => {
            let is_monster = ent.is_monster
                || matches!(
                    kind_name,
                    "slime"
                        | "magma_cube"
                        | "ghast"
                        | "phantom"
                        | "shulker"
                        | "hoglin"
                        | "ender_dragon"
                        | "wither"
                        | "blaze"
                        | "guardian"
                        | "elder_guardian"
                        | "warden"
                        | "breeze"
                        | "bogged"
                );
            if !is_monster {
                return None;
            }
        }
        "custom" => {
            if !custom_keywords.is_empty() {
                let kind_lc = kind_name.to_lowercase();
                let matched = custom_keywords
                    .iter()
                    .any(|kw| kind_lc.contains(kw) || (!ent.custom_name.is_empty() && ent.custom_name.contains(kw)));
                if !matched {
                    return None;
                }
            }
        }
        _ => {} // "all_mobs"
    }

    Some((ent.dist, ent.hp))
}

fn safe_nearest_entities<F: azalea::ecs::query::QueryFilter>(
    bot: &Client,
) -> Vec<NearbyEntity> {
    let mut ecs = bot.ecs.lock();
    let Some(my_world) = ecs.get::<azalea::world::InstanceName>(bot.entity).cloned() else {
        return Vec::new();
    };
    let Some(my_pos) = ecs.get::<Position>(bot.entity).copied() else {
        return Vec::new();
    };
    let tab_list = ecs.get::<azalea::local_player::TabList>(bot.entity).cloned();
    let mut q = ecs.query_filtered::<(
        azalea::ecs::entity::Entity,
        &azalea::world::InstanceName,
        &Position,
        Option<&EntityKindComponent>,
        Option<&EntityCustomName>,
        Option<&Health>,
        Option<&AbstractMonster>,
        Option<&Dead>,
        Option<&EntityPlayer>,
        Option<&azalea::player::GameProfileComponent>,
    ), F>();
    let mut found: Vec<NearbyEntity> = q
        .iter(&ecs)
        .filter(|(_, wn, _, _, _, _, _, _, _, _)| **wn == my_world)
        .map(|(entity, _, pos, kind_opt, cname_opt, hp_opt, mon_opt, dead_opt, player_opt, gp_opt)| {
            let vpos: Vec3 = **pos;
            let dist = vpos.distance_to(*my_pos);
            let kind = kind_opt.map(|k| kind_path(k.0)).unwrap_or_default();
            let custom_name = cname_opt
                .and_then(|c| c.0.as_ref().map(|t| strip_mc_colors(&t.to_string()).to_lowercase()))
                .unwrap_or_default();
            let hp = hp_opt.map(|h| h.0).unwrap_or(1.0);
            let is_player = player_opt.is_some() || kind == "player";
            let player_name = gp_opt
                .map(|gp| gp.name.trim().to_string())
                .unwrap_or_default();
            let in_tab_list = gp_opt.is_some_and(|gp| {
                tab_list
                    .as_ref()
                    .is_some_and(|tl| tl.contains_key(&gp.uuid))
            });
            NearbyEntity {
                entity,
                pos: vpos,
                dist,
                kind,
                custom_name,
                hp,
                is_monster: mon_opt.is_some(),
                is_dead: dead_opt.is_some(),
                is_player,
                player_name,
                in_tab_list,
            }
        })
        .collect();
    found.sort_by(|a, b| a.dist.partial_cmp(&b.dist).unwrap_or(std::cmp::Ordering::Equal));
    found
}

fn is_holding_sword(bot: &Client) -> bool {
    let Some(inv) = bot.get_component::<Inventory>() else {
        return false;
    };
    let slot_idx = 27usize + (inv.selected_hotbar_slot as usize).min(8);
    let Some(stack) = inv.inventory_menu.as_player().inventory.get(slot_idx) else {
        return false;
    };
    if stack.is_empty() {
        return false;
    }
    kind_path(stack.kind()).ends_with("_sword")
}

fn right_click_held_item_at(bot: &Client, target: Option<Vec3>) {
    let aim_override = target.map(|t| {
        let p = bot.position();
        let dx = t.x - p.x;
        let dy = t.y - (p.y + 1.62);
        let dz = t.z - p.z;
        let horiz = (dx * dx + dz * dz).sqrt().max(1e-6);
        let yaw = (-dx).atan2(dz).to_degrees() as f32;
        let pitch = (-dy).atan2(horiz).to_degrees().clamp(-90.0, 90.0) as f32;
        (yaw, pitch)
    });
    if let Some((yaw, pitch)) = aim_override {
        let _ = bot.set_direction(yaw, pitch);
    }
    let mut ecs = bot.ecs.lock();
    let seq = ecs
        .get_mut::<BlockStatePredictionHandler>(bot.entity)
        .map(|mut h| h.start_predicting())
        .unwrap_or(0);
    let (y_rot, x_rot) = aim_override.unwrap_or_else(|| {
        ecs.get::<LookDirection>(bot.entity)
            .map(|d| (d.y_rot(), d.x_rot()))
            .unwrap_or((0.0, 0.0))
    });
    ecs.trigger(SendGamePacketEvent::new(
        bot.entity,
        ServerboundUseItem {
            hand: InteractionHand::MainHand,
            seq,
            y_rot,
            x_rot,
        },
    ));
}

#[allow(dead_code)]
fn right_click_held_item(bot: &Client) {
    right_click_held_item_at(bot, None);
}

fn start_farm_killaura(
    bot: Client,
    manager: Arc<BotManager>,
    runner: Arc<AccountRunner>,
    session_id: u64,
) {
    let mut rt = runner.inner.lock();
    if let Some(old) = rt.killaura_task.take() {
        old.abort();
    }
    rt.phase = "mob_farming".to_string();

    let mgr = Arc::clone(&manager);
    let rnr = Arc::clone(&runner);
    let handle = tokio::spawn(async move {
        // Ensure bot actually reaches the map's configured farm coordinates BEFORE standing to fight!
        if let Some(acc_init) = mgr.get_account(&rnr.account_id) {
            let map_init = mgr.get_map_for_account(&acc_init);
            if map_init.released && map_init.mode != "lobby" && map_init.mode != "afk" {
                let target_coord = effective_target_coord(&acc_init, &map_init);
                let pos_now = bot.position();
                let horiz_now = ((pos_now.x - target_coord.x).powi(2)
                    + (pos_now.z - target_coord.z).powi(2))
                .sqrt();
                let dy_now = (pos_now.y - target_coord.y).abs();
                let wrong_map = is_at_hub(pos_now)
                    || (map_init.id != "map1" && is_on_map1_spawn_platform(pos_now))
                    || horiz_now > 80.0;
                if wrong_map {
                    mgr.log_acc(
                        &acc_init.id,
                        &acc_init.username,
                        "system",
                        format!(
                            "🧭 Farm Mob: bot chưa ở đúng bản đồ [{}] (cách {:.0}m) — tự động Warp và di chuyển tới bãi farm...",
                            map_init.name, horiz_now
                        ),
                    );
                    let bot_w = bot.clone();
                    let mgr_w = Arc::clone(&mgr);
                    let rnr_w = Arc::clone(&rnr);
                    rnr.spawn_flow_task(async move {
                        warp_to_selected_map_and_resume(
                            bot_w,
                            mgr_w,
                            rnr_w,
                            session_id,
                            "Farm quái — bot chưa ở đúng bản đồ",
                        )
                        .await;
                    });
                    return;
                } else if horiz_now > 2.5 || dy_now > 3.0 {
                    mgr.log_acc(
                        &acc_init.id,
                        &acc_init.username,
                        "system",
                        format!(
                            "🧭 Farm Mob: đang di chuyển tới vị trí farm ({:.1}, {:.1}, {:.1}) — cách {:.1}m...",
                            target_coord.x, target_coord.y, target_coord.z, horiz_now
                        ),
                    );
                    rnr.set_phase("navigating");
                    mgr.emit_state();
                    let label = format!("bãi farm {}", map_init.name);
                    let _ = navigate_to_coord(
                        &bot,
                        &mgr,
                        &rnr,
                        session_id,
                        target_coord,
                        1.2,
                        &label,
                    )
                    .await;
                    if !rnr.is_session_valid(&bot, session_id) {
                        return;
                    }
                    rnr.set_phase("mob_farming");
                    mgr.emit_state();
                }
            }
        }

        let mut last_equip_check = Instant::now() - Duration::from_secs(10);
        let mut last_attack_at = Instant::now() - Duration::from_secs(10);
        let mut last_chase_at = Instant::now() - Duration::from_secs(10);
        let mut last_skill_at = Instant::now() - Duration::from_secs(120);
        let mut loop_delay = Duration::from_millis(120);

        loop {
            sleep(loop_delay).await;
            if !rnr.is_session_valid(&bot, session_id) {
                break;
            }
            let Some(acc) = mgr.get_account(&rnr.account_id) else {
                break;
            };
            let map_is_farm = mgr.get_map_for_account(&acc).mode == "farm";
            if !acc.farm_mode && !map_is_farm {
                break;
            }
            // Pause gently if bot is currently collecting/warping or has a GUI container open (e.g. PV/Stats/Mastery)
            let has_open_gui = bot
                .get_component::<Inventory>()
                .is_some_and(|inv| inv.id != 0);
            if rnr.inner.lock().dang_thuc_thi_vao_dao || has_open_gui {
                loop_delay = Duration::from_millis(400);
                continue;
            }

            let farm = mgr.get_settings().farm;

            // Periodically ensure strongest weapon is equipped
            if farm.auto_equip_weapon && last_equip_check.elapsed() >= Duration::from_millis(4500) {
                last_equip_check = Instant::now();
                if let Some(wname) = equip_strongest_weapon(&bot).await {
                    let changed = {
                        let mut rt = rnr.inner.lock();
                        if rt.farm_weapon.as_deref() != Some(wname.as_str()) {
                            rt.farm_weapon = Some(wname.clone());
                            true
                        } else {
                            false
                        }
                    };
                    if changed {
                        mgr.log_acc(
                            &acc.id,
                            &acc.username,
                            "system",
                            format!("Farm Mob: đã trang bị vũ khí mạnh nhất [{wname}]."),
                        );
                        mgr.emit_state();
                    }
                }
            }

            let custom_keywords: Vec<String> = if farm.target_mode == "custom" {
                farm.target_filter
                    .split([',', ';', '\n'])
                    .map(|s| s.trim().to_lowercase())
                    .filter(|s| !s.is_empty())
                    .collect()
            } else {
                Vec::new()
            };

            let allow_players = farm.attack_players || farm.target_mode == "players_only";
            let own_usernames: HashSet<String> = if allow_players && farm.ignore_own_accounts {
                mgr.store
                    .lock()
                    .accounts
                    .iter()
                    .map(|a| a.username.trim().to_lowercase())
                    .collect()
            } else {
                HashSet::new()
            };

            let living_entities = if allow_players {
                safe_nearest_entities::<(
                    With<AbstractLiving>,
                    Without<ArmorStand>,
                    Without<Dead>,
                )>(&bot)
            } else {
                safe_nearest_entities::<(
                    With<AbstractLiving>,
                    Without<EntityPlayer>,
                    Without<ArmorStand>,
                    Without<Dead>,
                )>(&bot)
            };

            let mut in_range: Vec<(NearbyEntity, f64, f32)> = Vec::new();
            let mut nearest_chase: Option<(NearbyEntity, f64)> = None;
            let mut nearest_skill: Option<(NearbyEntity, f64)> = None;
            let skill_scan_range = farm.skill_range.clamp(2.0, 32.0).max(farm.attack_range);

            for ent in living_entities {
                let Some((dist, hp)) = is_valid_farm_target(
                    &ent,
                    bot.entity,
                    &farm,
                    &custom_keywords,
                    &own_usernames,
                ) else {
                    continue;
                };
                if farm.auto_skill
                    && dist <= skill_scan_range
                    && nearest_skill.as_ref().is_none_or(|(_, d)| dist < *d)
                {
                    nearest_skill = Some((ent.clone(), dist));
                }
                if dist <= farm.attack_range {
                    in_range.push((ent, dist, hp));
                } else if farm.auto_chase && dist <= farm.chase_range {
                    if nearest_chase.as_ref().is_none_or(|(_, d)| dist < *d) {
                        nearest_chase = Some((ent, dist));
                    }
                }
            }

            // Auto Skill (Lava): instant zero-lag aimed right-click while holding a sword whenever a nearby mob spawns
            if farm.auto_skill
                && let Some((skill_target, skill_dist)) = nearest_skill
            {
                let cd = Duration::from_secs_f64(farm.skill_cooldown_secs.clamp(0.25, 120.0));
                if last_skill_at.elapsed() >= cd && is_holding_sword(&bot) {
                    let aim = if farm.look_at_target {
                        Some(Vec3::new(
                            skill_target.pos.x,
                            skill_target.pos.y + 0.95,
                            skill_target.pos.z,
                        ))
                    } else {
                        None
                    };
                    right_click_held_item_at(&bot, aim);
                    last_skill_at = Instant::now();
                    mgr.log_acc(
                        &acc.id,
                        &acc.username,
                        "system",
                        format!(
                            "🔥 Auto Skill: chuột phải kiếm vào quái (cách {:.1}m • hồi chiêu {:.1}s).",
                            skill_dist,
                            farm.skill_cooldown_secs.clamp(0.25, 120.0)
                        ),
                    );
                }
            }

            if !in_range.is_empty() {
                apply_bot_power_profile(&bot, &rnr, 20, 20, 3);
                disable_sprint(&bot);
                if farm.priority == "lowest_hp" {
                    in_range.sort_by(|a, b| {
                        a.2.partial_cmp(&b.2)
                            .unwrap_or(std::cmp::Ordering::Equal)
                            .then_with(|| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
                    });
                } else {
                    in_range.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
                }

                let min_interval = Duration::from_secs_f64(1.0 / farm.attacks_per_sec.clamp(0.5, 20.0));
                let cooldown_ok = !farm.use_attack_cooldown || bot.attack_cooldown_remaining_ticks() == 0;

                if last_attack_at.elapsed() >= min_interval && cooldown_ok {
                    let count = farm.max_targets_per_tick.clamp(1, 20);
                    for (target, _, _) in in_range.into_iter().take(count) {
                        if farm.look_at_target {
                            bot.look_at(Vec3::new(target.pos.x, target.pos.y + 0.9, target.pos.z));
                        }
                        bot.attack(target.entity);
                    }
                    last_attack_at = Instant::now();
                }
                let pace_ms = ((1000.0 / farm.attacks_per_sec.clamp(0.5, 20.0)) * 0.5).clamp(50.0, 140.0) as u64;
                loop_delay = Duration::from_millis(pace_ms);
            } else if let Some((ref chase_target, _)) = nearest_chase {
                apply_bot_power_profile(&bot, &rnr, 20, 20, 3);
                if last_chase_at.elapsed() >= Duration::from_millis(900) {
                    last_chase_at = Instant::now();
                    let radius = (farm.attack_range - 0.8).max(1.5) as f32;
                    enable_sprint(&bot);
                    bot.start_goto_with_opts(
                        RadiusGoal::new(chase_target.pos, radius),
                        PathfinderOpts::new().allow_mining(false),
                    );
                }
                loop_delay = Duration::from_millis(180);
            } else {
                // Standing idle waiting for mobs to spawn — drop ECS FPS/TPS & scan rate automatically
                apply_bot_power_profile(&bot, &rnr, 10, 10, 3);
                if bot.is_goto_target_reached() {
                    disable_sprint(&bot);
                }
                loop_delay = Duration::from_millis(400);
            }
        }

        let mut rt = rnr.inner.lock();
        rt.killaura_task = None;
        if rt.phase == "mob_farming" {
            rt.phase = "online".to_string();
        }
        drop(rt);
        mgr.emit_state();
    });

    rt.killaura_task = Some(handle);
    drop(rt);
    manager.emit_state();
}

// ============================================================================
// BOSS FARM ENGINE (MAP 6 / MAP 7 / MAP 8 / MAP 9 / MAP 10)
// ============================================================================

fn spawn_boss_farm_task(
    bot: Client,
    manager: Arc<BotManager>,
    runner: Arc<AccountRunner>,
    session_id: u64,
    routes: Vec<BossFarmRoute>,
    start_idx: usize,
) {
    if routes.is_empty() {
        return;
    }
    let start_idx = start_idx % routes.len();
    let initial_route = routes[start_idx];
    let queue_ids: Vec<String> = routes.iter().map(|r| r.boss_map_id.to_string()).collect();

    runner.cancel_active_task();
    runner.task_cancelled.store(false, Ordering::SeqCst);
    {
        let mut rt = runner.inner.lock();
        if rt.session_id != session_id {
            return;
        }
        rt.manual_idle = false;
        rt.boss_farm_map = Some(initial_route.boss_map_id.to_string());
        rt.boss_farm_queue = queue_ids;
        rt.phase = "boss_farming".to_string();
    }
    manager.emit_state();

    // Ensure Auto Cất PV & Anti-AFK stay active while boss farming
    start_auto_pv_deposit_loop(bot.clone(), Arc::clone(&manager), Arc::clone(&runner), session_id);

    let mgr = Arc::clone(&manager);
    let rnr = Arc::clone(&runner);
    let handle = tokio::spawn(async move {
        run_boss_farm_flow(bot, mgr, rnr, session_id, routes, start_idx).await;
    });

    let mut rt = runner.inner.lock();
    if rt.session_id == session_id {
        rt.active_task_handle = Some(handle);
    } else {
        handle.abort();
    }
}

async fn warp_to_map_slot_direct(
    bot: &Client,
    manager: &Arc<BotManager>,
    runner: &Arc<AccountRunner>,
    session_id: u64,
    warp_slot: usize,
    warp_label: &str,
    acc_id: &str,
    username: &str,
) -> bool {
    let settings = manager.get_settings();
    let warp_cmd = if settings.warp_command.trim().is_empty() {
        "/warps".to_string()
    } else {
        settings.warp_command
    };
    let lobby_cmd = if settings.lobby_command.trim().is_empty() {
        "/boxmining".to_string()
    } else {
        settings.lobby_command
    };

    for attempt in 1..=2u8 {
        if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
            return false;
        }
        {
            let mut rt = runner.inner.lock();
            rt.waiting_for_warp_menu = false;
        }
        if bot
            .get_component::<Inventory>()
            .is_some_and(|inv| inv.id != 0 || inv.container_menu.is_some())
        {
            bot.get_inventory().close();
            sleep(Duration::from_millis(250)).await;
        }

        manager.log_acc(
            acc_id,
            username,
            "system",
            format!("👹 Mở {warp_cmd} để sang {warp_label} (slot {warp_slot}, lần {attempt}/2)..."),
        );

        let opened = open_command_gui_raw(bot, runner, session_id, &warp_cmd, 4500).await;
        if opened.is_none() {
            if attempt == 1 {
                manager.log_acc(
                    acc_id,
                    username,
                    "warn",
                    format!("Chưa mở được {warp_cmd} — thử gửi {lobby_cmd} rồi mở lại..."),
                );
                bot.chat(lobby_cmd.clone());
                sleep(Duration::from_secs(6)).await;
                continue;
            }
            return false;
        }

        sleep(Duration::from_millis(550)).await;
        if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
            return false;
        }

        let pos_before = bot.position();
        let clicked = {
            let inv = bot.get_inventory();
            if inv.id() == 0 {
                false
            } else if inv
                .slots()
                .and_then(|s| s.get(warp_slot).cloned())
                .is_some_and(|it| !it.is_empty())
            {
                inv.left_click(warp_slot);
                true
            } else {
                false
            }
        };
        if !clicked {
            let h = bot.get_inventory();
            if h.id() != 0 {
                h.close();
            }
            sleep(Duration::from_millis(600)).await;
            continue;
        }

        sleep(Duration::from_millis(250)).await;
        if bot
            .get_component::<Inventory>()
            .is_some_and(|i| i.id != 0 || i.container_menu.is_some())
        {
            bot.get_inventory().close();
        }

        let mut moved = false;
        for _ in 0..24 {
            sleep(Duration::from_millis(250)).await;
            if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
                return false;
            }
            if bot.position().distance_to(pos_before) > 4.0 {
                moved = true;
                sleep(Duration::from_millis(1200)).await;
                break;
            }
        }
        if moved {
            return true;
        }
        // Even if already standing right on the warp spawn of the target map, verify position settled
        sleep(Duration::from_millis(800)).await;
        if attempt == 2 {
            return true;
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
async fn walk_into_portal_and_wait_teleport(
    bot: &Client,
    manager: &Arc<BotManager>,
    runner: &AccountRunner,
    session_id: u64,
    portal_coord: Coord,
    anchor_coord: Coord,
    label: &str,
    acc_id: &str,
    username: &str,
    check_task_cancel: bool,
) -> bool {
    let icon = if check_task_cancel { "👹" } else { "🌀" };
    let portal_vec = portal_coord.to_vec3();
    let portal_bp = portal_coord.to_block_pos();
    let anchor_vec = anchor_coord.to_vec3();

    for attempt in 1..=3u8 {
        if !runner.is_session_valid(bot, session_id)
            || (check_task_cancel && runner.is_task_cancelled())
        {
            return false;
        }

        let cur = bot.position();
        if cur.distance_to(anchor_vec) < 420.0 && cur.distance_to(portal_vec) > 35.0 {
            return true;
        }

        // Long approach to portal (e.g. Map 11's ~65m walk to 1955, 14, 693) uses native navigator
        if cur.distance_to(portal_vec) > 18.0 {
            manager.log_acc(
                acc_id,
                username,
                "system",
                format!(
                    "{icon} Đang chạy tới {label} ({:.1}, {:.0}, {:.1}) — cách {:.1}m...",
                    portal_coord.x,
                    portal_coord.y,
                    portal_coord.z,
                    cur.distance_to(portal_vec)
                ),
            );
            let _ = navigate_to_coord(bot, manager, runner, session_id, portal_coord, 2.2, label).await;
            if !runner.is_session_valid(bot, session_id)
                || (check_task_cancel && runner.is_task_cancelled())
            {
                return false;
            }
            let after = bot.position();
            if after.distance_to(portal_vec) > 25.0 && after.distance_to(anchor_vec) < 420.0 {
                sleep(Duration::from_millis(1400)).await;
                return true;
            }
        }

        manager.log_acc(
            acc_id,
            username,
            "system",
            format!(
                "{icon} Đang bước ngược vào {label} ({:.1}, {:.0}, {:.1}) (lần {attempt}/3)...",
                portal_coord.x, portal_coord.y, portal_coord.z
            ),
        );

        let _nav_gen = runner.next_nav_gen();
        apply_bot_power_profile(bot, runner, 30, 20, 6);
        let approach_start = bot.position();
        let d_start_portal = approach_start.distance_to(portal_vec);

        // Compute a point 0.75m PAST portal_coord along the approach vector so direct push walks
        // cleanly THROUGH the portal trigger plane instead of stopping 0.3m short!
        let push_target = {
            let dx = portal_vec.x - approach_start.x;
            let dz = portal_vec.z - approach_start.z;
            let hlen = (dx * dx + dz * dz).sqrt();
            if hlen > 0.2 {
                Vec3::new(
                    portal_vec.x + (dx / hlen) * 0.75,
                    portal_vec.y,
                    portal_vec.z + (dz / hlen) * 0.75,
                )
            } else {
                portal_vec
            }
        };

        let mut direct_pushing = d_start_portal <= 5.0;
        if !direct_pushing {
            let opts = PathfinderOpts::new()
                .allow_mining(false)
                .retry_on_no_path(false)
                .min_timeout(PathfinderTimeout::Time(Duration::from_secs(1)))
                .max_timeout(PathfinderTimeout::Time(Duration::from_secs(4)));
            bot.start_goto_with_opts(BlockPosGoal(portal_bp), opts);
        }

        let mut last_pos = bot.position();
        let deadline = Instant::now() + Duration::from_secs(16);
        let mut push_started_at: Option<Instant> = None;
        let mut last_push_pos = last_pos;
        let mut stuck_ticks: u32 = 0;

        while Instant::now() < deadline {
            sleep(Duration::from_millis(120)).await;
            if !runner.is_session_valid(bot, session_id)
                || (check_task_cancel && runner.is_task_cancelled())
            {
                stop_pathfinding_clean(bot).await;
                bot.walk(WalkDirection::None);
                return false;
            }
            let pos = bot.position();
            let jumped_away = last_pos.distance_to(pos) > 15.0 && pos.distance_to(portal_vec) > 20.0;
            let near_target_map = pos.distance_to(anchor_vec) < 420.0 && pos.distance_to(portal_vec) > 35.0;
            if jumped_away || near_target_map {
                stop_pathfinding_clean(bot).await;
                bot.walk(WalkDirection::None);
                let chunk_wait_deadline = Instant::now() + Duration::from_millis(1200);
                while Instant::now() < chunk_wait_deadline {
                    let cp = bot.position();
                    let cbp = BlockPos::new(
                        cp.x.floor() as i32,
                        cp.y.floor() as i32,
                        cp.z.floor() as i32,
                    );
                    if is_chunk_loaded_at(bot, cbp) {
                        sleep(Duration::from_millis(180)).await;
                        break;
                    }
                    sleep(Duration::from_millis(80)).await;
                }
                let p = bot.position();
                manager.log_acc(
                    acc_id,
                    username,
                    "success",
                    format!(
                        "{icon} Đã qua cổng thành công ({:.1}, {:.1}, {:.1})!",
                        p.x, p.y, p.z
                    ),
                );
                return true;
            }
            last_pos = pos;

            let d_portal = pos.distance_to(portal_vec);
            if !direct_pushing && (d_portal <= 4.0 || bot.is_goto_target_reached()) {
                direct_pushing = true;
                stop_pathfinding_clean(bot).await;
            }

            if direct_pushing {
                let started = *push_started_at.get_or_insert_with(Instant::now);
                // Walk straight into/through the portal plane; if horizontal motion stalls on a step/edge, jump!
                let aim_pt = if d_portal > 0.6 { portal_vec } else { push_target };
                bot.look_at(Vec3::new(aim_pt.x, pos.y + 1.5, aim_pt.z));
                bot.walk(WalkDirection::Forward);

                if pos.distance_to(last_push_pos) < 0.04 {
                    stuck_ticks = stuck_ticks.saturating_add(1);
                    if stuck_ticks == 4 || stuck_ticks == 9 {
                        bot.jump();
                    }
                } else {
                    stuck_ticks = 0;
                    last_push_pos = pos;
                }

                if started.elapsed() >= Duration::from_secs(5) {
                    // Gently back out 0.5s before next retry attempt if portal didn't trigger yet
                    bot.walk(WalkDirection::Backward);
                    sleep(Duration::from_millis(450)).await;
                    bot.walk(WalkDirection::None);
                    break;
                }
            }
        }
        stop_pathfinding_clean(bot).await;
        bot.walk(WalkDirection::None);
        sleep(Duration::from_millis(300)).await;
    }

    false
}

enum BossHologramStatus {
    Ready(String),
    Countdown(String),
    Unknown,
}

fn clean_hologram_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '§' {
            let _ = chars.next();
            continue;
        }
        out.push(c);
    }
    normalize_mc_font(&out).trim().to_string()
}

/// Parses a Boss hologram countdown string (e.g. `"1m 12s"`, `"59s"`, `"01:00"`,
/// `"Hồi sinh: 2 phút 15 giây"`, `"1p 00s"`) into remaining seconds.
fn parse_boss_countdown_secs(text: &str) -> Option<u64> {
    let lc = text.to_lowercase();

    // 1. Check colon time formats first: "hh:mm:ss" or "mm:ss"
    let bytes = lc.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b':') {
                i += 1;
            }
            let tok = &lc[start..i];
            if tok.contains(':') {
                let parts: Vec<&str> = tok.split(':').filter(|p| !p.is_empty()).collect();
                if parts.len() == 2
                    && let (Ok(m), Ok(s)) = (parts[0].parse::<u64>(), parts[1].parse::<u64>())
                {
                    return Some(m.saturating_mul(60).saturating_add(s));
                }
                if parts.len() == 3
                    && let (Ok(h), Ok(m), Ok(s)) = (
                        parts[0].parse::<u64>(),
                        parts[1].parse::<u64>(),
                        parts[2].parse::<u64>(),
                    )
                {
                    return Some(
                        h.saturating_mul(3600)
                            .saturating_add(m.saturating_mul(60))
                            .saturating_add(s),
                    );
                }
            }
        } else {
            i += 1;
        }
    }

    // 2. Scan "<number><optional space><unit>" tokens (hours / minutes / seconds)
    let mut total_secs: u64 = 0;
    let mut matched_any = false;
    let chars: Vec<(usize, char)> = lc.char_indices().collect();
    let mut idx = 0usize;
    while idx < chars.len() {
        if chars[idx].1.is_ascii_digit() {
            let num_start = chars[idx].0;
            while idx < chars.len() && chars[idx].1.is_ascii_digit() {
                idx += 1;
            }
            let num_end = if idx < chars.len() {
                chars[idx].0
            } else {
                lc.len()
            };
            let Ok(val) = lc[num_start..num_end].parse::<u64>() else {
                continue;
            };
            while idx < chars.len() && chars[idx].1.is_whitespace() {
                idx += 1;
            }
            let unit_start = if idx < chars.len() {
                chars[idx].0
            } else {
                lc.len()
            };
            while idx < chars.len() && chars[idx].1.is_alphabetic() {
                idx += 1;
            }
            let unit_end = if idx < chars.len() {
                chars[idx].0
            } else {
                lc.len()
            };
            let unit = &lc[unit_start..unit_end];
            match unit {
                "h" | "hr" | "hrs" | "hour" | "hours" | "giờ" | "gio" | "g" => {
                    total_secs = total_secs.saturating_add(val.saturating_mul(3600));
                    matched_any = true;
                }
                "m" | "min" | "mins" | "minute" | "minutes" | "phút" | "phut" | "p" => {
                    total_secs = total_secs.saturating_add(val.saturating_mul(60));
                    matched_any = true;
                }
                "s" | "sec" | "secs" | "second" | "seconds" | "giây" | "giay" => {
                    total_secs = total_secs.saturating_add(val);
                    matched_any = true;
                }
                _ => {}
            }
        } else {
            idx += 1;
        }
    }
    if matched_any { Some(total_secs) } else { None }
}

/// Scans floating holograms (`TextDisplay` via `EntityText` AND `ArmorStand` via `EntityCustomName`)
/// around the Boss beacon (`<= 14m` from `anchor`) to detect:
/// - `Ready`: hologram shows `"Sẵn sàng"` (time to jump and spawn the Boss!)
/// - `Countdown`: hologram shows remaining spawn time (e.g. `"1m 12s"`, `"45s"`)
/// - `Unknown`: no boss hologram detected nearby
fn scan_boss_spawn_hologram(bot: &Client, anchor: Vec3) -> BossHologramStatus {
    let mut ecs = bot.ecs.lock();
    let Some(my_world) = ecs.get::<azalea::world::InstanceName>(bot.entity).cloned() else {
        return BossHologramStatus::Unknown;
    };
    let mut q = ecs.query::<(
        &azalea::world::InstanceName,
        &Position,
        Option<&EntityText>,
        Option<&EntityCustomName>,
    )>();

    let mut parsed_countdown_found: Option<String> = None;
    let mut fallback_countdown_found: Option<String> = None;
    for (world, pos, text_opt, custom_name_opt) in q.iter(&ecs) {
        if world != &my_world {
            continue;
        }
        if (**pos).distance_to(anchor) > 14.0 {
            continue;
        }

        let mut raw_texts: [Option<String>; 2] = [None, None];
        if let Some(t) = text_opt {
            raw_texts[0] = Some(t.0.to_string());
        }
        if let Some(cn) = custom_name_opt
            && let Some(ref ft) = cn.0
        {
            raw_texts[1] = Some(ft.to_string());
        }

        for raw in raw_texts.into_iter().flatten() {
            let clean = clean_hologram_text(&raw);
            if clean.is_empty() {
                continue;
            }
            let lc = clean.to_lowercase();
            if lc.contains("sẵn sàng")
                || lc.contains("san sang")
                || lc.contains("sẵn sang")
                || lc.contains("san sàng")
                || lc.contains("ready")
            {
                return BossHologramStatus::Ready(clean);
            }
            if parse_boss_countdown_secs(&clean).is_some() {
                if parsed_countdown_found.is_none() {
                    parsed_countdown_found = Some(clean);
                }
                continue;
            }
            let has_digit = lc.chars().any(|c| c.is_ascii_digit());
            let has_time_unit = lc.contains('m')
                || lc.contains('s')
                || lc.contains(':')
                || lc.contains("phút")
                || lc.contains("phut")
                || lc.contains("giây")
                || lc.contains("giay");
            if has_digit && has_time_unit && fallback_countdown_found.is_none() {
                fallback_countdown_found = Some(clean);
            }
        }
    }

    match parsed_countdown_found.or(fallback_countdown_found) {
        Some(t) => BossHologramStatus::Countdown(t),
        None => BossHologramStatus::Unknown,
    }
}

fn is_valid_boss_arena_entity(
    ent: &NearbyEntity,
    bot_entity: azalea::ecs::entity::Entity,
    anchor: Vec3,
) -> bool {
    if ent.entity == bot_entity || ent.is_dead || ent.hp <= 0.0 {
        return false;
    }
    if matches!(
        ent.kind.as_str(),
        "player"
            | "armor_stand"
            | "villager"
            | "wandering_trader"
            | "interaction"
            | "item"
            | "experience_orb"
            | "item_frame"
            | "glow_item_frame"
            | "painting"
            | "leash_knot"
            | "marker"
            | "text_display"
            | "item_display"
            | "block_display"
    ) {
        return false;
    }
    let dx = ent.pos.x - anchor.x;
    let dz = ent.pos.z - anchor.z;
    let dy = (ent.pos.y - anchor.y).abs();
    (dx * dx + dz * dz).sqrt() <= 36.0 && dy <= 16.0
}

fn stack_matches_helmet(stack: &ItemStack, helmet_name: &str) -> bool {
    if stack.is_empty() {
        return false;
    }
    let needle = normalize_mc_font(&strip_mc_colors(helmet_name))
        .trim()
        .to_lowercase();
    if needle.is_empty() {
        return false;
    }
    let words: Vec<&str> = needle.split_whitespace().collect();

    let mut candidates: Vec<String> = Vec::with_capacity(3);
    if let Some(c) = stack.get_component::<CustomName>() {
        candidates.push(normalize_mc_font(&strip_mc_colors(&c.name.to_string())).to_lowercase());
    }
    if let Some(c) = stack.get_component::<ItemName>() {
        candidates.push(normalize_mc_font(&strip_mc_colors(&c.name.to_string())).to_lowercase());
    }
    candidates.push(
        normalize_mc_font(&kind_path(stack.kind()).replace('_', " ")).to_lowercase(),
    );

    candidates.iter().any(|cand| {
        cand.contains(&needle) || (!words.is_empty() && words.iter().all(|w| cand.contains(w)))
    })
}

/// Safely places any item currently on the cursor (`Inventory.carried`) back into a verified
/// EMPTY player slot inside the player's own inventory (`id == 0`).
async fn put_carried_back_in_player_inv(
    bot: &Client,
    handle: &ContainerHandleRef,
    preferred_slot: Option<usize>,
) -> bool {
    if is_cursor_carried_empty(bot) {
        return true;
    }
    for _ in 0..4 {
        if !bot.logged_in() {
            return is_cursor_carried_empty(bot);
        }
        let all_slots = handle.slots().unwrap_or_default();
        let empty_slot = preferred_slot
            .filter(|&p| (9..45).contains(&p) && all_slots.get(p).is_some_and(|s| s.is_empty()))
            .or_else(|| {
                (36..45)
                    .chain(9..36)
                    .find(|&idx| all_slots.get(idx).is_some_and(|s| s.is_empty()))
            });
        let Some(empty_slot) = empty_slot else {
            return false;
        };
        handle.left_click(empty_slot);
        sleep(Duration::from_millis(160)).await;
        let deadline = Instant::now() + Duration::from_millis(650);
        while Instant::now() < deadline {
            if is_cursor_carried_empty(bot) {
                break;
            }
            sleep(Duration::from_millis(35)).await;
        }
        if is_cursor_carried_empty(bot) {
            sleep(Duration::from_millis(120)).await;
            if is_cursor_carried_empty(bot) {
                return true;
            }
        }
    }
    is_cursor_carried_empty(bot)
}

#[allow(clippy::too_many_arguments)]
async fn equip_helmet_by_name(
    bot: &Client,
    manager: &Arc<BotManager>,
    runner: &Arc<AccountRunner>,
    session_id: u64,
    helmet_name: &str,
    acc_id: &str,
    username: &str,
) -> bool {
    if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
        return false;
    }
    // Close any open external container first so we interact with the player's own inventory menu
    if bot
        .get_component::<Inventory>()
        .is_some_and(|inv| inv.id != 0)
    {
        bot.get_inventory().close();
        sleep(Duration::from_millis(250)).await;
    }
    if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
        return false;
    }

    let (already_equipped, found_slot) = {
        let Some(inv) = bot.get_component::<Inventory>() else {
            return false;
        };
        let player = inv.inventory_menu.as_player();
        if player
            .armor
            .first()
            .is_some_and(|s| stack_matches_helmet(s, helmet_name))
        {
            (true, None)
        } else {
            let mut slot_opt = None;
            // Search main inventory (0..27 -> menu 9..=35) then hotbar (27..36 -> menu 36..=44)
            for (i, st) in player.inventory.iter().take(36).enumerate() {
                if stack_matches_helmet(st, helmet_name) {
                    slot_opt = Some(9 + i);
                    break;
                }
            }
            (false, slot_opt)
        }
    };

    if already_equipped {
        manager.log_acc(
            acc_id,
            username,
            "system",
            format!("🪖 Đã trang bị sẵn mũ [{helmet_name}]."),
        );
        return true;
    }

    let Some(src_slot) = found_slot else {
        manager.log_acc(
            acc_id,
            username,
            "warn",
            format!("⚠️ Không tìm thấy mũ [{helmet_name}] trong túi đồ — tiếp tục di chuyển!"),
        );
        return false;
    };

    let Some(handle) = bot.open_inventory() else {
        manager.log_acc(
            acc_id,
            username,
            "warn",
            format!("⚠️ Không mở được túi đồ để trang bị mũ [{helmet_name}]."),
        );
        return false;
    };
    sleep(Duration::from_millis(120)).await;

    if !is_cursor_carried_empty(bot) {
        let _ = put_carried_back_in_player_inv(bot, &handle, None).await;
    }

    handle.left_click(src_slot);
    sleep(Duration::from_millis(160)).await;
    let pick_deadline = Instant::now() + Duration::from_millis(600);
    while Instant::now() < pick_deadline {
        if !is_cursor_carried_empty(bot) {
            break;
        }
        sleep(Duration::from_millis(50)).await;
    }

    if !is_cursor_carried_empty(bot) {
        // Player inventory helmet armor slot is menu index 5
        handle.left_click(5usize);
        sleep(Duration::from_millis(240)).await;
        if !is_cursor_carried_empty(bot) {
            // Put swapped-out helmet back into the source slot first, or any verified empty slot
            handle.left_click(src_slot);
            sleep(Duration::from_millis(220)).await;
            if !is_cursor_carried_empty(bot) {
                let _ = put_carried_back_in_player_inv(bot, &handle, Some(src_slot)).await;
            }
        }
    }

    handle.close();
    sleep(Duration::from_millis(220)).await;

    let equipped_ok = bot.get_component::<Inventory>().is_some_and(|inv| {
        inv.inventory_menu
            .as_player()
            .armor
            .first()
            .is_some_and(|s| stack_matches_helmet(s, helmet_name))
    });
    if equipped_ok {
        manager.log_acc(
            acc_id,
            username,
            "success",
            format!("🪖 Đã tự động trang bị mũ [{helmet_name}] từ túi đồ!"),
        );
    } else {
        manager.log_acc(
            acc_id,
            username,
            "warn",
            format!("⚠️ Chưa xác nhận trang bị thành công mũ [{helmet_name}]."),
        );
    }
    equipped_ok
}

fn is_water_block_state(st: azalea::block::BlockState) -> bool {
    if st == azalea::block::BlockState::AIR || st.is_air() {
        return false;
    }
    let bt = Box::<dyn azalea::block::BlockTrait>::from(st);
    matches!(
        bt.id(),
        "water" | "bubble_column" | "kelp" | "kelp_plant" | "seagrass" | "tall_seagrass"
    )
}

fn is_dry_passable_state(st: azalea::block::BlockState) -> bool {
    azalea::pathfinder::world::is_block_state_passable(st)
}

fn is_solid_blocking_state(st: azalea::block::BlockState) -> bool {
    !is_dry_passable_state(st) && !is_water_block_state(st)
}

fn is_dry_standable_at(guard: &azalea::world::Instance, bp: BlockPos) -> bool {
    guard
        .get_block_state(bp.down(1))
        .is_some_and(is_solid_blocking_state)
        && guard
            .get_block_state(bp)
            .is_some_and(is_dry_passable_state)
        && guard
            .get_block_state(bp.up(1))
            .is_some_and(is_dry_passable_state)
}

/// Vanilla Minecraft 1.21 `LocalPlayer.goDownInWater()`:
/// Azalea sends `ServerboundPlayerInput { shift: true }` when `bot.set_crouching(true)`
/// is active, but does not apply the client-side `-0.03999999910593033` Y-velocity impulse
/// per game tick in water. Running this on every `Event::Tick` while crouching in water
/// restores exact vanilla Shift-diving speed (~3.6 blocks/s instead of ~0.5 blocks/s).
fn apply_vanilla_water_shift_dive_tick(bot: &Client) {
    if !bot.crouching() {
        return;
    }
    let mut ecs = bot.ecs.lock();
    if let Some(mut physics) = ecs.get_mut::<azalea::entity::Physics>(bot.entity)
        && physics.is_in_water()
    {
        physics.velocity.y = (physics.velocity.y - 0.039_999_999_105_930_33).max(-0.20);
    }
}

fn is_bot_in_water(bot: &Client) -> bool {
    if bot
        .get_component::<azalea::entity::Physics>()
        .is_some_and(|p| p.is_in_water())
    {
        return true;
    }
    let pos = bot.position();
    let feet = BlockPos::new(
        pos.x.floor() as i32,
        pos.y.floor() as i32,
        pos.z.floor() as i32,
    );
    let head = feet.up(1);
    let world = bot.world();
    let guard = world.read();
    for bp in [feet, head] {
        if guard.get_block_state(bp).is_some_and(is_water_block_state) {
            return true;
        }
    }
    false
}

fn is_coord_near_water(bot: &Client, coord: Coord, radius: i32) -> bool {
    let cx = coord.x.floor() as i32;
    let cy = coord.y.floor() as i32;
    let cz = coord.z.floor() as i32;
    let world = bot.world();
    let guard = world.read();
    for dx in -radius..=radius {
        for dz in -radius..=radius {
            for dy in -1..=2 {
                let bp = BlockPos::new(cx + dx, cy + dy, cz + dz);
                if guard.get_block_state(bp).is_some_and(is_water_block_state) {
                    return true;
                }
            }
        }
    }
    false
}

fn has_step_obstacle_ahead(bot: &Client, dest_vec: Vec3) -> bool {
    let pos = bot.position();
    let dx = dest_vec.x - pos.x;
    let dz = dest_vec.z - pos.z;
    let horiz = (dx * dx + dz * dz).sqrt();
    if horiz < 0.25 {
        return false;
    }
    let ux = dx / horiz;
    let uz = dz / horiz;
    let by = pos.y.floor() as i32;
    let world = bot.world();
    let guard = world.read();
    for dist in [0.65_f64, 1.05_f64] {
        let rx = (pos.x + ux * dist).floor() as i32;
        let rz = (pos.z + uz * dist).floor() as i32;
        let feet_ahead = BlockPos::new(rx, by, rz);
        let solid_low = guard
            .get_block_state(feet_ahead)
            .is_some_and(is_solid_blocking_state);
        let clear_mid = guard
            .get_block_state(feet_ahead.up(1))
            .is_some_and(is_dry_passable_state);
        let clear_top = guard
            .get_block_state(feet_ahead.up(2))
            .is_some_and(is_dry_passable_state);
        if solid_low && clear_mid && clear_top {
            return true;
        }
    }
    false
}

/// Checks whether walking straight from `bot.position()` toward `dest_vec` reaches open water
/// within `max_dist` without hitting a 2+ block solid wall or unloaded chunk.
fn has_clear_water_ahead(bot: &Client, dest_vec: Vec3, max_dist: f64) -> bool {
    let pos = bot.position();
    let dx = dest_vec.x - pos.x;
    let dz = dest_vec.z - pos.z;
    let horiz = (dx * dx + dz * dz).sqrt();
    if horiz < 0.3 {
        return false;
    }
    let ux = dx / horiz;
    let uz = dz / horiz;
    let by = pos.y.floor() as i32;
    let min_drop_y = (by - 35).max(dest_vec.y.floor() as i32 - 4);
    let max_step = horiz.min(max_dist);
    let world = bot.world();
    let guard = world.read();

    let mut d = 0.75_f64;
    while d <= max_step + 0.01 {
        let rx = (pos.x + ux * d).floor() as i32;
        let rz = (pos.z + uz * d).floor() as i32;
        let Some(st_low) = guard.get_block_state(BlockPos::new(rx, by, rz)) else {
            return false;
        };
        let Some(st_mid) = guard.get_block_state(BlockPos::new(rx, by + 1, rz)) else {
            return false;
        };
        let st_top = guard.get_block_state(BlockPos::new(rx, by + 2, rz));
        let mid_solid = is_solid_blocking_state(st_mid);
        let low_solid = is_solid_blocking_state(st_low);
        let top_solid = st_top.is_some_and(is_solid_blocking_state);
        if mid_solid && (low_solid || top_solid) {
            return false;
        }
        for y in (min_drop_y..=(by + 1)).rev() {
            let Some(st) = guard.get_block_state(BlockPos::new(rx, y, rz)) else {
                break;
            };
            if !is_dry_passable_state(st) {
                if is_water_block_state(st) {
                    return true;
                }
                break;
            }
        }
        d += 0.75;
    }
    false
}

fn find_nearest_water_shore_block(bot: &Client, dest_vec: Vec3) -> Option<BlockPos> {
    let bot_pos = bot.position();
    let bot_to_dest = bot_pos.distance_to(dest_vec);
    let bot_y = bot_pos.y.floor() as i32;
    let dest_y = dest_vec.y.floor() as i32;
    let min_y = (bot_y - 14).max(dest_y - 2);
    let max_y = bot_y + 10;

    let world = bot.world();
    let guard = world.read();

    let scan_area = |center_x: i32,
                     center_z: i32,
                     radius: i32,
                     require_closer_than_bot: bool|
     -> Option<BlockPos> {
        let mut best: Option<(BlockPos, f64)> = None;
        for dx in -radius..=radius {
            for dz in -radius..=radius {
                let x = center_x + dx;
                let z = center_z + dz;
                for y in min_y..=max_y {
                    let bp = BlockPos::new(x, y, z);
                    if !is_dry_standable_at(&guard, bp) {
                        continue;
                    }
                    let mut touches_water = false;
                    'water_check: for (ox, oz) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
                        for step in 1..=2 {
                            let wx = x + ox * step;
                            let wz = z + oz * step;
                            let drop_min = y - 30;
                            for wy in (drop_min..=y).rev() {
                                let Some(st) = guard.get_block_state(BlockPos::new(wx, wy, wz))
                                else {
                                    break;
                                };
                                if !is_dry_passable_state(st) {
                                    if is_water_block_state(st) {
                                        touches_water = true;
                                        break 'water_check;
                                    }
                                    break;
                                }
                            }
                        }
                    }
                    if !touches_water {
                        continue;
                    }
                    let c = bp.center();
                    let d_dest = c.distance_to(dest_vec);
                    if require_closer_than_bot && d_dest >= bot_to_dest {
                        continue;
                    }
                    let score = d_dest + 0.20 * c.distance_to(bot_pos);
                    if best.is_none_or(|(_, bs)| score < bs) {
                        best = Some((bp, score));
                    }
                }
            }
        }
        best.map(|(bp, _)| bp)
    };

    scan_area(dest_vec.x.floor() as i32, dest_vec.z.floor() as i32, 22, false)
        .or_else(|| scan_area(bot_pos.x.floor() as i32, bot_pos.z.floor() as i32, 24, true))
}

async fn run_short_dry_leg_until_water<G: azalea::pathfinder::goals::Goal + Send + Sync + 'static>(
    bot: &Client,
    runner: &AccountRunner,
    session_id: u64,
    goal: G,
    dest_vec: Vec3,
    max_dur: Duration,
    allow_high_drop: bool,
) {
    let opts = PathfinderOpts::new()
        .allow_mining(false)
        .retry_on_no_path(false)
        .min_timeout(PathfinderTimeout::Time(Duration::from_secs(1)))
        .max_timeout(PathfinderTimeout::Time(Duration::from_secs(4)));
    let opts = if allow_high_drop {
        opts.successors_fn(map6_map8_high_drop_move)
    } else {
        opts
    };

    bot.start_goto_with_opts(goal, opts);
    let started = Instant::now();
    let mut last_progress_pos = bot.position();
    let mut last_progress_at = Instant::now();

    while started.elapsed() < max_dur {
        sleep(Duration::from_millis(100)).await;
        if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
            break;
        }
        if is_bot_in_water(bot) || has_clear_water_ahead(bot, dest_vec, 10.0) {
            break;
        }
        if bot.is_goto_target_reached() {
            break;
        }
        let pos = bot.position();
        if pos.distance_to(last_progress_pos) > 0.15 {
            last_progress_pos = pos;
            last_progress_at = Instant::now();
        } else if last_progress_at.elapsed() >= Duration::from_millis(2200) {
            break;
        }
    }
    stop_pathfinding_clean(bot).await;
}

/// Unified water-entry & 3D swim/dive navigator for BOTH AFK water pools and Boss Farm Map 6 (Ocean).
/// - Phase 1 walks ONLY to the nearest dry shore/edge facing `dest` (NEVER calls Azalea A* on `dest`
///   with lateral escape circling around water!).
/// - Phase 2 jumps straight over any 1-block pool curb / dock lip into water and steers 3D directly
///   to `dest` (sinking smoothly without jumping when above `dest.y`, floating up when below `dest.y`).
#[allow(clippy::too_many_arguments)]
async fn navigate_to_water_target(
    bot: &Client,
    manager: &Arc<BotManager>,
    runner: &AccountRunner,
    session_id: u64,
    dest: Coord,
    arrival_radius: f64,
    label: &str,
    allow_high_drop: bool,
    hold_shift_to_dive: bool,
) -> bool {
    if allow_high_drop {
        // Keep vertical velocity scale = 1.0 when Shift-diving (Map 6 Ocean) so server dive boost is never blocked!
        let v_scale = if hold_shift_to_dive { 1.0 } else { 0.0 };
        bot.set_anti_knockback(true, 0.0, v_scale);
    }

    let reached = async {
        let dest_vec = dest.to_vec3();

        // Wait briefly for chunks near bot / toward target to load before scanning water shore
        {
            let init_pos = bot.position();
            let dx = dest_vec.x - init_pos.x;
            let dz = dest_vec.z - init_pos.z;
            let hlen = (dx * dx + dz * dz).sqrt().max(0.1);
            let probe_d = hlen.min(18.0);
            let probe_bp = BlockPos::new(
                (init_pos.x + (dx / hlen) * probe_d).floor() as i32,
                init_pos.y.floor() as i32,
                (init_pos.z + (dz / hlen) * probe_d).floor() as i32,
            );
            let wait_deadline = Instant::now() + Duration::from_millis(800);
            while Instant::now() < wait_deadline {
                if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
                    return false;
                }
                if is_chunk_loaded_at(bot, probe_bp) || is_chunk_loaded_at(bot, dest.to_block_pos()) {
                    break;
                }
                sleep(Duration::from_millis(75)).await;
            }
        }

        let start_pos = bot.position();
        let start_horiz =
            ((start_pos.x - dest_vec.x).powi(2) + (start_pos.z - dest_vec.z).powi(2)).sqrt();
        if start_horiz <= arrival_radius && (start_pos.y - dest_vec.y).abs() <= 1.6 {
            stop_pathfinding_clean(bot).await;
            bot.walk(WalkDirection::None);
            disable_sprint(bot);
            return true;
        }

        // Phase 1: Dry approach strictly to the water edge (up to 3 short legs)
        for _ in 0..3 {
            if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
                return false;
            }
            if is_bot_in_water(bot) || has_clear_water_ahead(bot, dest_vec, 12.0) {
                break;
            }
            let pos_before = bot.position();
            let d_before = pos_before.distance_to(dest_vec);
            if let Some(shore_bp) = find_nearest_water_shore_block(bot, dest_vec) {
                run_short_dry_leg_until_water(
                    bot,
                    runner,
                    session_id,
                    BlockPosGoal(shore_bp),
                    dest_vec,
                    Duration::from_secs(10),
                    allow_high_drop,
                )
                .await;
            } else {
                let dx = dest_vec.x - pos_before.x;
                let dz = dest_vec.z - pos_before.z;
                let hlen = (dx * dx + dz * dz).sqrt().max(0.1);
                let step = hlen.min(22.0);
                let gx = (pos_before.x + (dx / hlen) * step).floor() as i32;
                let gz = (pos_before.z + (dz / hlen) * step).floor() as i32;
                run_short_dry_leg_until_water(
                    bot,
                    runner,
                    session_id,
                    XZGoal { x: gx, z: gz },
                    dest_vec,
                    Duration::from_secs(8),
                    allow_high_drop,
                )
                .await;
            }
            if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
                return false;
            }
            let pos_after = bot.position();
            let moved_closer = d_before - pos_after.distance_to(dest_vec);
            if pos_after.distance_to(pos_before) < 0.6 && moved_closer < 0.6 {
                break;
            }
        }

        // Phase 2: Jump straight into water & 3D swim / dive / stand at exact `dest`
        let _ = label;
        stop_pathfinding_clean(bot).await;
        apply_bot_power_profile(bot, runner, 25, 20, 6);

        let started = Instant::now();
        let mut last_progress_pos = bot.position();
        let mut last_progress_at = Instant::now();
        let mut dry_stuck_since: Option<Instant> = None;
        let mut detour_count: u8 = 0;
        let mut logged_shift_dive = false;
        let mut ok = false;

        while started.elapsed() < Duration::from_secs(45) {
            if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
                break;
            }
            let pos = bot.position();
            let horiz = ((pos.x - dest_vec.x).powi(2) + (pos.z - dest_vec.z).powi(2)).sqrt();
            let dy = (pos.y - dest_vec.y).abs();
            if horiz <= arrival_radius && dy <= 1.6 {
                bot.set_crouching(false);
                bot.walk(WalkDirection::None);
                disable_sprint(bot);
                sleep(Duration::from_millis(120)).await;
                ok = true;
                break;
            }

            if pos.distance_to(last_progress_pos) > 0.12 {
                last_progress_pos = pos;
                last_progress_at = Instant::now();
                dry_stuck_since = None;
            }

            if is_bot_in_water(bot) {
                dry_stuck_since = None;
                let need_dive_down = pos.y > dest_vec.y + 0.55;
                if hold_shift_to_dive && need_dive_down {
                    bot.set_crouching(true);
                    if !logged_shift_dive {
                        logged_shift_dive = true;
                        if let Some(acc) = manager.get_account(&runner.account_id) {
                            manager.log_acc(
                                &acc.id,
                                &acc.username,
                                "system",
                                "🤿 Đã xuống nước Map 6 — đang giữ Shift để lặn xuống vị trí Boss nhanh hơn...",
                            );
                        }
                    }
                } else {
                    bot.set_crouching(false);
                }

                if horiz <= 0.35 {
                    bot.walk(WalkDirection::None);
                    disable_sprint(bot);
                    if pos.y < dest_vec.y - 0.35 {
                        bot.jump();
                    }
                } else if need_dive_down {
                    // Above target depth -> look down & dive smoothly WITHOUT jumping (holding Shift on Map 6!)
                    bot.look_at(Vec3::new(dest_vec.x, dest_vec.y, dest_vec.z));
                    if hold_shift_to_dive {
                        bot.walk(WalkDirection::Forward);
                    } else if horiz > 2.5 {
                        bot.sprint(SprintDirection::Forward);
                    } else {
                        bot.walk(WalkDirection::Forward);
                    }
                } else if pos.y < dest_vec.y - 0.35 {
                    // Below target depth -> look slightly up & float upward
                    bot.look_at(Vec3::new(dest_vec.x, dest_vec.y + 1.0, dest_vec.z));
                    if horiz > 3.5 {
                        bot.sprint(SprintDirection::Forward);
                    } else {
                        bot.walk(WalkDirection::Forward);
                    }
                    bot.jump();
                } else {
                    // At correct Y band (AFK pool or underwater boss floor)
                    bot.look_at(Vec3::new(dest_vec.x, pos.y + 1.0, dest_vec.z));
                    if horiz > 4.0 {
                        bot.sprint(SprintDirection::Forward);
                    } else {
                        bot.walk(WalkDirection::Forward);
                    }
                    if last_progress_at.elapsed() >= Duration::from_millis(650) {
                        bot.jump();
                        last_progress_at = Instant::now();
                    }
                }
            } else {
                // Still dry on shore / pool rim / dock -> walk/sprint straight toward water & hop curbs
                bot.set_crouching(false);
                bot.look_at(Vec3::new(dest_vec.x, pos.y + 0.8, dest_vec.z));
                if horiz > 3.5 && has_clear_water_ahead(bot, dest_vec, 12.0) {
                    bot.sprint(SprintDirection::Forward);
                } else {
                    bot.walk(WalkDirection::Forward);
                }
                if has_step_obstacle_ahead(bot, dest_vec) {
                    bot.jump();
                } else if last_progress_at.elapsed() >= Duration::from_millis(450) {
                    bot.jump();
                    last_progress_at = Instant::now();
                }

                let stuck_t = *dry_stuck_since.get_or_insert_with(Instant::now);
                if stuck_t.elapsed() >= Duration::from_millis(2000) && detour_count < 3 {
                    detour_count += 1;
                    bot.walk(WalkDirection::None);
                    disable_sprint(bot);
                    if let Some(shore_bp) = find_nearest_water_shore_block(bot, dest_vec) {
                        run_short_dry_leg_until_water(
                            bot,
                            runner,
                            session_id,
                            BlockPosGoal(shore_bp),
                            dest_vec,
                            Duration::from_secs(6),
                            allow_high_drop,
                        )
                        .await;
                    } else {
                        // Brief sidestep around a pillar/railing (alternating ±65°)
                        let sign = if detour_count % 2 == 1 { 1.0_f64 } else { -1.0_f64 };
                        let (sin_a, cos_a) = (65.0_f64 * sign).to_radians().sin_cos();
                        let dx = dest_vec.x - pos.x;
                        let dz = dest_vec.z - pos.z;
                        let hlen = (dx * dx + dz * dz).sqrt().max(0.1);
                        let ux = (dx / hlen) * cos_a - (dz / hlen) * sin_a;
                        let uz = (dx / hlen) * sin_a + (dz / hlen) * cos_a;
                        let side_started = Instant::now();
                        while side_started.elapsed() < Duration::from_millis(550) {
                            if !runner.is_session_valid(bot, session_id)
                                || runner.is_task_cancelled()
                                || is_bot_in_water(bot)
                            {
                                break;
                            }
                            let cp = bot.position();
                            bot.look_at(Vec3::new(cp.x + ux * 3.0, cp.y + 0.8, cp.z + uz * 3.0));
                            bot.walk(WalkDirection::Forward);
                            bot.jump();
                            sleep(Duration::from_millis(60)).await;
                        }
                        bot.walk(WalkDirection::None);
                        disable_sprint(bot);
                    }
                    dry_stuck_since = None;
                    last_progress_pos = bot.position();
                    last_progress_at = Instant::now();
                }
            }

            sleep(Duration::from_millis(60)).await;
        }

        bot.set_crouching(false);
        bot.walk(WalkDirection::None);
        disable_sprint(bot);
        ok
    }
    .await;

    if runner.is_session_valid(bot, session_id) {
        bot.set_crouching(false);
        if allow_high_drop {
            bot.set_anti_knockback(manager.get_settings().anti_knockback_enabled, 0.0, 0.0);
        }
    }
    reached
}

/// Navigates to `ladder_base` and climbs up to `ladder_top` (supports vertical ladders/vines/scaffolding
/// using continuous `set_jumping(true)` + facing-aware backing-wall push, AND falls back to `dungeon_noel_move`
/// stair/step climbing if the ramp is built from stairs/slabs instead of ladder blocks).
#[allow(clippy::too_many_arguments)]
async fn climb_ladder_to_coord(
    bot: &Client,
    manager: &Arc<BotManager>,
    runner: &AccountRunner,
    session_id: u64,
    ladder_base: Coord,
    ladder_top: Coord,
    boss_anchor: Coord,
    acc_id: &str,
    username: &str,
    label: &str,
) -> bool {
    let anchor_vec = boss_anchor.to_vec3();
    let base_vec = ladder_base.to_vec3();
    let top_vec = ladder_top.to_vec3();

    {
        let p = bot.position();
        let h_top = ((p.x - top_vec.x).powi(2) + (p.z - top_vec.z).powi(2)).sqrt();
        if p.distance_to(anchor_vec) < 45.0 || (h_top <= 2.0 && p.y >= top_vec.y - 0.5) {
            return true;
        }
    }

    // Step A: Walk cleanly to ladder base (retry once if first pass stopped short)
    for base_try in 0..2u8 {
        let p = bot.position();
        let h_base = ((p.x - base_vec.x).powi(2) + (p.z - base_vec.z).powi(2)).sqrt();
        if h_base <= 1.6 && (p.y - base_vec.y).abs() <= 1.8 {
            break;
        }
        let _ = navigate_to_coord(
            bot,
            manager,
            runner,
            session_id,
            ladder_base,
            0.9,
            "chân thang Boss Map 7",
        )
        .await;
        if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
            return false;
        }
        if base_try == 0 {
            sleep(Duration::from_millis(200)).await;
        }
    }

    // Step B: Scan loaded world for nearest climbable column (ladder/vine/scaffolding) + exact top Y + backing wall!
    struct ClimbCol {
        x: i32,
        z: i32,
        min_y: i32,
        max_y: i32,
        wall_dx: f64,
        wall_dz: f64,
        bid: String,
    }
    let climb_col: Option<ClimbCol> = {
        let min_x = ladder_base.x.min(ladder_top.x).floor() as i32 - 3;
        let max_x = ladder_base.x.max(ladder_top.x).floor() as i32 + 3;
        let min_y = ladder_base.y.min(ladder_top.y).floor() as i32 - 1;
        let max_y = ladder_base.y.max(ladder_top.y).floor() as i32 + 2;
        let min_z = ladder_base.z.min(ladder_top.z).floor() as i32 - 3;
        let max_z = ladder_base.z.max(ladder_top.z).floor() as i32 + 3;
        let mid_x = (ladder_base.x + ladder_top.x) * 0.5;
        let mid_z = (ladder_base.z + ladder_top.z) * 0.5;
        let world = bot.world();
        let guard = world.read();
        let mut best: Option<(ClimbCol, f64)> = None;
        for x in min_x..=max_x {
            for z in min_z..=max_z {
                let mut col_min: Option<i32> = None;
                let mut col_max: Option<i32> = None;
                let mut wall_dir: Option<(f64, f64)> = None;
                let mut found_bid: Option<String> = None;
                for y in min_y..=max_y {
                    let bp = BlockPos::new(x, y, z);
                    if let Some(st) = guard.get_block_state(bp) {
                        let bid = Box::<dyn azalea::block::BlockTrait>::from(st).id();
                        if matches!(
                            bid,
                            "ladder"
                                | "vine"
                                | "twisting_vines"
                                | "twisting_vines_plant"
                                | "weeping_vines"
                                | "weeping_vines_plant"
                                | "cave_vines"
                                | "cave_vines_plant"
                                | "scaffolding"
                        ) {
                            col_min = Some(col_min.map_or(y, |m| m.min(y)));
                            col_max = Some(col_max.map_or(y, |m| m.max(y)));
                            if found_bid.is_none() {
                                found_bid = Some(bid.to_string());
                            }
                            if wall_dir.is_none()
                                && let Some(facing) =
                                    st.property::<azalea::block::properties::FacingCardinal>()
                            {
                                // Backing wall is opposite the ladder's facing direction!
                                wall_dir = Some(match facing {
                                    azalea::block::properties::FacingCardinal::North => (0.0, 1.0),
                                    azalea::block::properties::FacingCardinal::South => (0.0, -1.0),
                                    azalea::block::properties::FacingCardinal::West => (1.0, 0.0),
                                    azalea::block::properties::FacingCardinal::East => (-1.0, 0.0),
                                });
                            }
                        }
                    }
                }
                if let (Some(cmin), Some(cmax), Some(bid)) = (col_min, col_max, found_bid) {
                    let cx = x as f64 + 0.5;
                    let cz = z as f64 + 0.5;
                    let d = ((cx - mid_x).powi(2) + (cz - mid_z).powi(2)).sqrt();
                    let (wdx, wdz) = wall_dir.unwrap_or_else(|| {
                        let dx = top_vec.x - cx;
                        let dz = top_vec.z - cz;
                        let h = (dx * dx + dz * dz).sqrt();
                        if h > 0.1 { (dx / h, dz / h) } else { (0.0, 0.0) }
                    });
                    if best.as_ref().is_none_or(|(_, bd)| d < *bd) {
                        best = Some((
                            ClimbCol {
                                x,
                                z,
                                min_y: cmin,
                                max_y: cmax,
                                wall_dx: wdx,
                                wall_dz: wdz,
                                bid,
                            },
                            d,
                        ));
                    }
                }
            }
        }
        best.map(|(c, _)| c)
    };

    if let Some(ref col) = climb_col {
        manager.log_acc(
            acc_id,
            username,
            "system",
            format!(
                "🪜 Tìm thấy khối leo [{}] tại ({}, {}..={}, {}) — đang áp sát & giữ Space leo lên ({:.1}, {:.0}, {:.1})...",
                col.bid, col.x, col.min_y, col.max_y, col.z, ladder_top.x, ladder_top.y, ladder_top.z
            ),
        );
        // Walk cleanly up to the exact base of the climbable column if > 1.2m away
        let p_now = bot.position();
        let d_col0 = ((col.x as f64 + 0.5 - p_now.x).powi(2)
            + (col.z as f64 + 0.5 - p_now.z).powi(2))
        .sqrt();
        if d_col0 > 1.2 {
            let base_col = Coord::new(
                col.x as f64 + 0.5 - col.wall_dx * 0.35,
                col.min_y as f64,
                col.z as f64 + 0.5 - col.wall_dz * 0.35,
            );
            let _ = navigate_to_coord(
                bot,
                manager,
                runner,
                session_id,
                base_col,
                0.75,
                "chân thang leo Boss Map 7",
            )
            .await;
            if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
                return false;
            }
        }
    } else {
        // No ladder/vine block found -> likely stairs/slabs ("cầu thang")! Try `dungeon_noel_move` pathfinder first!
        manager.log_acc(
            acc_id,
            username,
            "system",
            format!(
                "🪜 Không thấy khối ladder (cầu thang/bậc đá) — dùng pathfinder leo bậc lên ({:.1}, {:.0}, {:.1})...",
                ladder_top.x, ladder_top.y, ladder_top.z
            ),
        );
        stop_pathfinding_clean(bot).await;
        bot.start_goto_with_opts(
            BlockPosGoal(ladder_top.to_block_pos()),
            PathfinderOpts::new()
                .allow_mining(false)
                .retry_on_no_path(false)
                .min_timeout(PathfinderTimeout::Time(Duration::from_secs(2)))
                .max_timeout(PathfinderTimeout::Time(Duration::from_secs(6)))
                .successors_fn(dungeon_noel_move),
        );
        let nav_dl = Instant::now() + Duration::from_secs(9);
        let mut prev_nav = bot.position();
        while Instant::now() < nav_dl {
            sleep(Duration::from_millis(80)).await;
            if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
                stop_pathfinding_clean(bot).await;
                return false;
            }
            let p = bot.position();
            if p.distance_to(prev_nav) > 15.0 || p.distance_to(anchor_vec) < 45.0 {
                stop_pathfinding_clean(bot).await;
                return true;
            }
            prev_nav = p;
            let h_top = ((p.x - top_vec.x).powi(2) + (p.z - top_vec.z).powi(2)).sqrt();
            if h_top <= 1.35 && p.y >= top_vec.y - 0.45 {
                stop_pathfinding_clean(bot).await;
                return true;
            }
            if bot.is_goto_target_reached() {
                break;
            }
        }
        stop_pathfinding_clean(bot).await;
    }

    // Step C: Direct continuous-Space (`set_jumping(true)`) ladder climb / stair push loop
    stop_pathfinding_clean(bot).await;
    bot.set_crouching(false);
    disable_sprint(bot);
    apply_bot_power_profile(bot, runner, 30, 20, 6);

    let started = Instant::now();
    let mut last_pos = bot.position();
    let mut last_progress_pos = last_pos;
    let mut last_progress_at = Instant::now();
    let mut tried_nav_fallback = false;
    let mut reached = false;
    let climb_exit_y = climb_col
        .as_ref()
        .map(|c| (c.max_y as f64 + 0.92).max(top_vec.y - 0.12))
        .unwrap_or(top_vec.y - 0.12);

    while started.elapsed() < Duration::from_secs(24) {
        if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
            break;
        }
        let pos = bot.position();
        let jumped_teleport = pos.distance_to(last_pos) > 15.0;
        last_pos = pos;

        if jumped_teleport || pos.distance_to(anchor_vec) < 45.0 {
            bot.set_jumping(false);
            bot.walk(WalkDirection::None);
            disable_sprint(bot);
            let wait_deadline = Instant::now() + Duration::from_millis(1200);
            while Instant::now() < wait_deadline {
                let cp = bot.position();
                let cbp = BlockPos::new(
                    cp.x.floor() as i32,
                    cp.y.floor() as i32,
                    cp.z.floor() as i32,
                );
                if is_chunk_loaded_at(bot, cbp) {
                    sleep(Duration::from_millis(180)).await;
                    break;
                }
                sleep(Duration::from_millis(80)).await;
            }
            manager.log_acc(
                acc_id,
                username,
                "success",
                format!("👹 Đã vào khu {label} sau khi leo thang!"),
            );
            return true;
        }

        let horiz_to_top = ((pos.x - top_vec.x).powi(2) + (pos.z - top_vec.z).powi(2)).sqrt();
        if horiz_to_top <= 1.35 && pos.y >= top_vec.y - 0.45 {
            reached = true;
            break;
        }

        if pos.distance_to(last_progress_pos) > 0.08 {
            last_progress_pos = pos;
            last_progress_at = Instant::now();
        } else if last_progress_at.elapsed() >= Duration::from_secs(4) && !tried_nav_fallback {
            tried_nav_fallback = true;
            bot.set_jumping(false);
            bot.walk(WalkDirection::None);
            disable_sprint(bot);
            let _ = navigate_to_coord(
                bot,
                manager,
                runner,
                session_id,
                ladder_top,
                1.2,
                "đỉnh thang Boss Map 7",
            )
            .await;
            stop_pathfinding_clean(bot).await;
            last_progress_pos = bot.position();
            last_progress_at = Instant::now();
            continue;
        }

        if let Some(ref col) = climb_col {
            let cx = col.x as f64 + 0.5;
            let cz = col.z as f64 + 0.5;
            let d_col = ((cx - pos.x).powi(2) + (cz - pos.z).powi(2)).sqrt();
            if pos.y < climb_exit_y {
                if d_col > 0.42 {
                    // Walk straight into the center of the ladder column first
                    bot.look_at(Vec3::new(cx, pos.y + 1.5, cz));
                    bot.walk(WalkDirection::Forward);
                    let h_col = bot
                        .get_component::<azalea::entity::Physics>()
                        .is_some_and(|p| p.horizontal_collision);
                    bot.set_jumping(d_col <= 1.15 || h_col);
                } else {
                    // Inside ladder column -> hold Space continuously + push gently into backing wall!
                    bot.set_jumping(true);
                    if col.wall_dx.abs() > 0.01 || col.wall_dz.abs() > 0.01 {
                        bot.look_at(Vec3::new(
                            cx + col.wall_dx * 0.65,
                            pos.y + 1.5,
                            cz + col.wall_dz * 0.65,
                        ));
                        bot.walk(WalkDirection::Forward);
                    } else {
                        bot.walk(WalkDirection::None);
                    }
                }
            } else {
                // Reached top rung -> step cleanly forward onto the top platform (`ladder_top`)!
                bot.look_at(Vec3::new(top_vec.x, pos.y + 1.5, top_vec.z));
                bot.walk(WalkDirection::Forward);
                bot.set_jumping(pos.y < top_vec.y - 0.05);
            }
        } else {
            // Stairs / sloped blocks: walk directly toward `ladder_top`, jumping only on collisions
            bot.look_at(Vec3::new(top_vec.x, pos.y + 1.5, top_vec.z));
            bot.walk(WalkDirection::Forward);
            let h_col = bot
                .get_component::<azalea::entity::Physics>()
                .is_some_and(|p| p.horizontal_collision);
            bot.set_jumping(h_col && pos.y < top_vec.y - 0.1);
        }

        sleep(Duration::from_millis(40)).await;
    }

    bot.set_jumping(false);
    bot.walk(WalkDirection::None);
    disable_sprint(bot);
    if reached {
        sleep(Duration::from_millis(250)).await;
    } else if runner.is_session_valid(bot, session_id) {
        let fp = bot.position();
        manager.log_acc(
            acc_id,
            username,
            "warn",
            format!(
                "⚠️ Chưa lên tới đỉnh thang ({:.1}, {:.0}, {:.1}) — vị trí hiện tại ({:.1}, {:.1}, {:.1}).",
                ladder_top.x, ladder_top.y, ladder_top.z, fp.x, fp.y, fp.z
            ),
        );
    }
    reached
}

async fn run_boss_farm_flow(
    bot: Client,
    manager: Arc<BotManager>,
    runner: Arc<AccountRunner>,
    session_id: u64,
    routes: Vec<BossFarmRoute>,
    start_idx: usize,
) {
    if routes.is_empty() {
        return;
    }
    let Some(acc) = manager.get_account(&runner.account_id) else {
        return;
    };
    let acc_id = acc.id.clone();
    let username = acc.username.clone();
    let is_multi = routes.len() > 1;
    let mut route_idx = start_idx % routes.len();
    let mut rotated_from_prev = false;
    let mut consecutive_entry_failures = 0usize;

    'rotation: loop {
        if !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled() {
            break 'rotation;
        }

        let route = routes[route_idx];
        let next_idx = (route_idx + 1) % routes.len();
        let next_route = routes[next_idx];
        let anchor_vec = route.boss_anchor.to_vec3();

        {
            let mut rt = runner.inner.lock();
            if rt.session_id == session_id {
                rt.boss_farm_map = Some(route.boss_map_id.to_string());
            }
        }
        manager.emit_state();

        if rotated_from_prev && is_multi {
            manager.log_acc(
                &acc_id,
                &username,
                "system",
                format!(
                    "👹 Xoay vòng Boss ({}/{}) — chuyển sang {}...",
                    route_idx + 1,
                    routes.len(),
                    route.boss_map_label
                ),
            );
        }

        // Look up warp_slot dynamically from store so custom slot edits still work
        let warp_slot = {
            let store = manager.store.lock();
            store
                .maps
                .iter()
                .find(|m| m.id == route.warp_map_id)
                .map(|m| m.warp_slot)
                .unwrap_or(route.default_warp_slot)
        };

        // STEP 1 & 2: Warp to next map (7/8/9/10/11) and walk back through reverse portal unless already at boss arena on initial start
        let already_at_arena =
            !rotated_from_prev && bot.position().distance_to(anchor_vec) <= 45.0;
        if already_at_arena {
            manager.log_acc(
                &acc_id,
                &username,
                "system",
                format!(
                    "👹 Bot đã ở gần khu {} — đi thẳng tới tọa độ đứng farm ({:.2}, {:.0}, {:.2}).",
                    route.boss_map_label,
                    route.boss_anchor.x,
                    route.boss_anchor.y,
                    route.boss_anchor.z
                ),
            );
        } else {
            let warp_label = route.warp_map_id.to_uppercase();
            let warped = warp_to_map_slot_direct(
                &bot,
                &manager,
                &runner,
                session_id,
                warp_slot,
                &warp_label,
                &acc_id,
                &username,
            )
            .await;
            if !warped || !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled() {
                if !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled() {
                    break 'rotation;
                }
                if !is_multi {
                    manager.log_acc(
                        &acc_id,
                        &username,
                        "error",
                        format!(
                            "👹 Không warp được sang {warp_label} để vào {}.",
                            route.boss_map_label
                        ),
                    );
                    break 'rotation;
                }
                consecutive_entry_failures += 1;
                manager.log_acc(
                    &acc_id,
                    &username,
                    "warn",
                    format!(
                        "⚠️ Không warp được sang {warp_label} để vào {} — tạm bỏ qua sang {}!",
                        route.boss_map_label, next_route.boss_map_label
                    ),
                );
                let pause_ticks = if consecutive_entry_failures >= routes.len() {
                    consecutive_entry_failures = 0;
                    40 // 10s cooldown when all maps fail consecutively
                } else {
                    10 // 2.5s brief pause
                };
                for _ in 0..pause_ticks {
                    sleep(Duration::from_millis(250)).await;
                    if !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled() {
                        break 'rotation;
                    }
                }
                route_idx = next_idx;
                rotated_from_prev = true;
                continue 'rotation;
            }

            let portal_label = format!("cổng ngược từ {warp_label} về {}", route.boss_map_label);
            let entered_portal = walk_into_portal_and_wait_teleport(
                &bot,
                &manager,
                &runner,
                session_id,
                route.portal_coord,
                route.boss_anchor,
                &portal_label,
                &acc_id,
                &username,
                true,
            )
            .await;
            if !entered_portal
                || !runner.is_session_valid(&bot, session_id)
                || runner.is_task_cancelled()
            {
                if !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled() {
                    break 'rotation;
                }
                if !is_multi {
                    manager.log_acc(
                        &acc_id,
                        &username,
                        "error",
                        format!("👹 Chưa đi qua được {portal_label} — đã dừng Farm Boss."),
                    );
                    break 'rotation;
                }
                consecutive_entry_failures += 1;
                manager.log_acc(
                    &acc_id,
                    &username,
                    "warn",
                    format!(
                        "⚠️ Chưa đi qua được {portal_label} — tạm chuyển sang {}!",
                        next_route.boss_map_label
                    ),
                );
                let pause_ticks = if consecutive_entry_failures >= routes.len() {
                    consecutive_entry_failures = 0;
                    40
                } else {
                    10
                };
                for _ in 0..pause_ticks {
                    sleep(Duration::from_millis(250)).await;
                    if !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled() {
                        break 'rotation;
                    }
                }
                route_idx = next_idx;
                rotated_from_prev = true;
                continue 'rotation;
            }
        }

        consecutive_entry_failures = 0;

        // STEP 2.2: Equip required helmet (e.g. Scuba Helmet for Map 6, Hazmat Helmet for Map 7)
        if let Some(helmet_name) = route.required_helmet {
            let _ = equip_helmet_by_name(
                &bot,
                &manager,
                &runner,
                session_id,
                helmet_name,
                &acc_id,
                &username,
            )
            .await;
            if !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled() {
                break 'rotation;
            }
        }

        // STEP 2.5: Optional ladder climb waypoint (Map 7 – Acid)
        if !already_at_arena
            && let (Some(pre_climb), Some(climb_top)) =
                (route.pre_climb_coord, route.climb_target_coord)
        {
            manager.log_acc(
                &acc_id,
                &username,
                "system",
                format!(
                    "👹 Đang đi tới chân thang ({:.2}, {:.0}, {:.2}) và leo lên ({:.1}, {:.0}, {:.1})...",
                    pre_climb.x, pre_climb.y, pre_climb.z, climb_top.x, climb_top.y, climb_top.z
                ),
            );
            let _ = climb_ladder_to_coord(
                &bot,
                &manager,
                &runner,
                session_id,
                pre_climb,
                climb_top,
                route.boss_anchor,
                &acc_id,
                &username,
                route.boss_map_label,
            )
            .await;
            if !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled() {
                break 'rotation;
            }
            sleep(Duration::from_millis(350)).await;
        }

        // STEP 3: Walk / swim to exact Boss Farm anchor coordinate
        manager.log_acc(
            &acc_id,
            &username,
            "system",
            format!(
                "👹 Đang di chuyển tới tọa độ {} ({:.2}, {:.1}, {:.2})...",
                route.boss_map_label,
                route.boss_anchor.x,
                route.boss_anchor.y,
                route.boss_anchor.z
            ),
        );
        let arrived_anchor = if route.underwater {
            navigate_to_water_target(
                &bot,
                &manager,
                &runner,
                session_id,
                route.boss_anchor,
                1.4,
                route.boss_map_label,
                true,
                true,
            )
            .await
        } else {
            navigate_to_coord(
                &bot,
                &manager,
                &runner,
                session_id,
                route.boss_anchor,
                1.1,
                route.boss_map_label,
            )
            .await
        };
        if !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled() {
            break 'rotation;
        }
        if arrived_anchor {
            manager.log_acc(
                &acc_id,
                &username,
                "success",
                format!(
                    "👹 Đã tới tọa độ {} ({:.2}, {:.1}, {:.2}) — bắt đầu quét & đánh Boss{}!",
                    route.boss_map_label,
                    route.boss_anchor.x,
                    route.boss_anchor.y,
                    route.boss_anchor.z,
                    if is_multi { " (chế độ xoay vòng)" } else { " liên tục" }
                ),
            );
        } else {
            manager.log_acc(
                &acc_id,
                &username,
                "warn",
                format!(
                    "👹 Đang ở gần khu {} (cách {:.1}m) — bắt đầu quét Boss xung quanh!",
                    route.boss_map_label,
                    bot.position().distance_to(anchor_vec)
                ),
            );
        }

        // STEP 4: Continuous Boss Scan, Attack (no movement if already in range!),
        // hologram "Sẵn sàng" detection -> jump to spawn Boss.
        // In multi-boss mode: if Boss isn't ready yet, ALWAYS wait until it spawns & is defeated;
        // once defeated, wait at anchor until respawn countdown drops to <= 1 minute (<= 60s), then warp to next Boss!
        let arrived_at = Instant::now();
        let mut last_equip_check = Instant::now() - Duration::from_secs(10);
        let mut last_attack_at = Instant::now() - Duration::from_secs(10);
        let mut last_chase_at = Instant::now() - Duration::from_secs(10);
        let mut last_skill_at = Instant::now() - Duration::from_secs(120);
        let mut last_summon_jump_at = Instant::now() - Duration::from_secs(10);
        let mut last_fallback_jump_at = Instant::now();
        let mut last_countdown_log_at = Instant::now() - Duration::from_secs(60);
        let mut last_post_kill_log_at = Instant::now() - Duration::from_secs(60);
        let mut last_mob_seen_at = Instant::now();
        let mut countdown_after_engage_since: Option<Instant> = None;
        let mut killed_boss_at: Option<Instant> = None;
        let mut initial_unknown_probe_done = false;
        let mut chasing = false;
        let mut engaged_boss = false;
        let mut advance_to_next = false;
        let mut loop_delay = Duration::from_millis(120);

        loop {
            sleep(loop_delay).await;
            if !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled() {
                break;
            }

            // Pause gently while Auto Cất PV or another GUI container is open
            let has_open_gui = bot
                .get_component::<Inventory>()
                .is_some_and(|inv| inv.id != 0);
            if has_open_gui {
                loop_delay = Duration::from_millis(350);
                continue;
            }

            let farm = manager.get_settings().farm;

            // Periodically equip strongest weapon
            if farm.auto_equip_weapon && last_equip_check.elapsed() >= Duration::from_millis(4500) {
                last_equip_check = Instant::now();
                if let Some(wname) = equip_strongest_weapon(&bot).await {
                    let changed = {
                        let mut rt = runner.inner.lock();
                        if rt.farm_weapon.as_deref() != Some(wname.as_str()) {
                            rt.farm_weapon = Some(wname.clone());
                            true
                        } else {
                            false
                        }
                    };
                    if changed {
                        manager.log_acc(
                            &acc_id,
                            &username,
                            "system",
                            format!("👹 Farm Boss: đã trang bị vũ khí mạnh nhất [{wname}]."),
                        );
                        manager.emit_state();
                    }
                }
            }

            let living = safe_nearest_entities::<(
                With<AbstractLiving>,
                Without<EntityPlayer>,
                Without<ArmorStand>,
                Without<Dead>,
            )>(&bot);

            let mut in_range: Vec<NearbyEntity> = Vec::new();
            let mut out_of_range: Vec<NearbyEntity> = Vec::new();
            let mut nearest_skill: Option<NearbyEntity> = None;
            let mut any_arena_mob_alive = false;
            let skill_scan_range = farm.skill_range.clamp(2.0, 32.0).max(farm.attack_range);

            for ent in living {
                if !is_valid_boss_arena_entity(&ent, bot.entity, anchor_vec) {
                    continue;
                }
                any_arena_mob_alive = true;
                if farm.auto_skill
                    && ent.dist <= skill_scan_range
                    && nearest_skill.as_ref().is_none_or(|n| ent.dist < n.dist)
                {
                    nearest_skill = Some(ent.clone());
                }
                if ent.dist <= farm.attack_range {
                    in_range.push(ent);
                } else if farm.boss_auto_chase
                    && ent.dist <= farm.boss_chase_range.clamp(4.0, 36.0)
                {
                    out_of_range.push(ent);
                }
            }

            // Optional Auto Skill (zero-lag aimed cast)
            if farm.auto_skill
                && let Some(skill_target) = nearest_skill
            {
                let cd = Duration::from_secs_f64(farm.skill_cooldown_secs.clamp(0.25, 120.0));
                if last_skill_at.elapsed() >= cd && is_holding_sword(&bot) {
                    let aim = if farm.look_at_target {
                        Some(Vec3::new(
                            skill_target.pos.x,
                            skill_target.pos.y + 0.95,
                            skill_target.pos.z,
                        ))
                    } else {
                        None
                    };
                    right_click_held_item_at(&bot, aim);
                    last_skill_at = Instant::now();
                }
            }

            // Multi-boss Phase B: Boss on this map has ALREADY been defeated -> return to anchor and wait
            // until the Boss respawn countdown reaches <= 1 minute (<= 60s), then warp to next Boss map!
            if is_multi
                && let Some(killed_at) = killed_boss_at
            {
                if chasing {
                    stop_pathfinding_clean(&bot).await;
                    chasing = false;
                }
                if route.underwater {
                    bot.set_crouching(false);
                    bot.walk(WalkDirection::None);
                }

                // Self-defend in-place if a stray mob walks into attack range while waiting
                if !in_range.is_empty() {
                    let min_interval =
                        Duration::from_secs_f64(1.0 / farm.attacks_per_sec.clamp(0.5, 20.0));
                    let cooldown_ok =
                        !farm.use_attack_cooldown || bot.attack_cooldown_remaining_ticks() == 0;
                    if last_attack_at.elapsed() >= min_interval && cooldown_ok {
                        let count = farm.max_targets_per_tick.clamp(1, 20);
                        for target in in_range.into_iter().take(count) {
                            if farm.look_at_target {
                                bot.look_at(Vec3::new(
                                    target.pos.x,
                                    target.pos.y + 0.9,
                                    target.pos.z,
                                ));
                            }
                            bot.attack(target.entity);
                        }
                        last_attack_at = Instant::now();
                    }
                } else if bot.position().distance_to(anchor_vec) > 2.2 {
                    // Return to anchor so we stand right beside the Boss beacon hologram to read its countdown
                    if route.underwater {
                        let _ = navigate_to_water_target(
                            &bot,
                            &manager,
                            &runner,
                            session_id,
                            route.boss_anchor,
                            1.5,
                            route.boss_map_label,
                            true,
                            true,
                        )
                        .await;
                    } else {
                        let _ = navigate_to_coord(
                            &bot,
                            &manager,
                            &runner,
                            session_id,
                            route.boss_anchor,
                            1.3,
                            route.boss_map_label,
                        )
                        .await;
                    }
                }

                match scan_boss_spawn_hologram(&bot, anchor_vec) {
                    BossHologramStatus::Countdown(txt) => match parse_boss_countdown_secs(&txt) {
                        Some(rem_secs) if rem_secs <= 60 => {
                            if killed_at.elapsed() >= Duration::from_millis(2200) {
                                manager.log_acc(
                                    &acc_id,
                                    &username,
                                    "success",
                                    format!(
                                        "👹 {} hồi còn {txt} (≤ 1 phút) — tự động warp sang {}!",
                                        route.boss_map_label, next_route.boss_map_label
                                    ),
                                );
                                advance_to_next = true;
                                break;
                            }
                            loop_delay = Duration::from_millis(220);
                        }
                        Some(_rem_secs) => {
                            if last_post_kill_log_at.elapsed() >= Duration::from_secs(20) {
                                last_post_kill_log_at = Instant::now();
                                manager.log_acc(
                                    &acc_id,
                                    &username,
                                    "system",
                                    format!(
                                        "⏳ Đã đánh xong {} (còn {txt}) — đợi thời gian còn ≤ 1 phút mới warp sang {}...",
                                        route.boss_map_label, next_route.boss_map_label
                                    ),
                                );
                            }
                            apply_bot_power_profile(&bot, &runner, 10, 10, 4);
                            loop_delay = Duration::from_millis(350);
                        }
                        None => {
                            if killed_at.elapsed() >= Duration::from_secs(60) {
                                manager.log_acc(
                                    &acc_id,
                                    &username,
                                    "success",
                                    format!(
                                        "👹 Đã đợi đủ 1 phút sau khi hạ {} ({txt}) — tự động warp sang {}!",
                                        route.boss_map_label, next_route.boss_map_label
                                    ),
                                );
                                advance_to_next = true;
                                break;
                            }
                            apply_bot_power_profile(&bot, &runner, 10, 10, 4);
                            loop_delay = Duration::from_millis(350);
                        }
                    },
                    BossHologramStatus::Ready(txt) => {
                        if killed_at.elapsed() >= Duration::from_millis(2200) {
                            manager.log_acc(
                                &acc_id,
                                &username,
                                "success",
                                format!(
                                    "👹 {} đã hiện [{txt}] sau khi hạ Boss — tự động warp sang {}!",
                                    route.boss_map_label, next_route.boss_map_label
                                ),
                            );
                            advance_to_next = true;
                            break;
                        }
                        loop_delay = Duration::from_millis(220);
                    }
                    BossHologramStatus::Unknown => {
                        if killed_at.elapsed() >= Duration::from_secs(60) {
                            manager.log_acc(
                                &acc_id,
                                &username,
                                "success",
                                format!(
                                    "👹 Đã đợi 1 phút sau khi hạ {} — tự động warp sang {}!",
                                    route.boss_map_label, next_route.boss_map_label
                                ),
                            );
                            advance_to_next = true;
                            break;
                        }
                        if last_post_kill_log_at.elapsed() >= Duration::from_secs(20) {
                            last_post_kill_log_at = Instant::now();
                            manager.log_acc(
                                &acc_id,
                                &username,
                                "system",
                                format!(
                                    "⏳ Đã đánh xong {} — đang đọc đồng hồ hồi sinh (đợi còn ≤ 1 phút để sang {})...",
                                    route.boss_map_label, next_route.boss_map_label
                                ),
                            );
                        }
                        apply_bot_power_profile(&bot, &runner, 10, 10, 4);
                        loop_delay = Duration::from_millis(350);
                    }
                }
                continue;
            }

            if !in_range.is_empty() {
                // TARGET ALREADY IN ATTACK RANGE -> DO NOT MOVE! Stop any active walk immediately and attack!
                apply_bot_power_profile(&bot, &runner, 20, 20, 4);
                if chasing {
                    safe_force_stop_pathfinding(&bot);
                    bot.walk(WalkDirection::None);
                    disable_sprint(&bot);
                    chasing = false;
                }
                if route.underwater {
                    bot.set_crouching(false);
                    bot.walk(WalkDirection::None);
                }
                engaged_boss = true;
                last_mob_seen_at = Instant::now();
                countdown_after_engage_since = None;

                in_range.sort_by(|a, b| {
                    let a_boss = a.custom_name.contains("boss");
                    let b_boss = b.custom_name.contains("boss");
                    b_boss
                        .cmp(&a_boss)
                        .then_with(|| a.dist.partial_cmp(&b.dist).unwrap_or(std::cmp::Ordering::Equal))
                });

                let min_interval = Duration::from_secs_f64(1.0 / farm.attacks_per_sec.clamp(0.5, 20.0));
                let cooldown_ok =
                    !farm.use_attack_cooldown || bot.attack_cooldown_remaining_ticks() == 0;
                if last_attack_at.elapsed() >= min_interval && cooldown_ok {
                    let count = farm.max_targets_per_tick.clamp(1, 20);
                    for target in in_range.into_iter().take(count) {
                        if farm.look_at_target {
                            bot.look_at(Vec3::new(target.pos.x, target.pos.y + 0.9, target.pos.z));
                        }
                        bot.attack(target.entity);
                    }
                    last_attack_at = Instant::now();
                }
                let pace_ms = ((1000.0 / farm.attacks_per_sec.clamp(0.5, 20.0)) * 0.5)
                    .clamp(50.0, 140.0) as u64;
                loop_delay = Duration::from_millis(pace_ms);
            } else if !out_of_range.is_empty() {
                // Target outside attack range -> walk cleanly until within attack range!
                apply_bot_power_profile(&bot, &runner, 20, 20, 4);
                engaged_boss = true;
                last_mob_seen_at = Instant::now();
                countdown_after_engage_since = None;

                out_of_range.sort_by(|a, b| {
                    let a_boss = a.custom_name.contains("boss");
                    let b_boss = b.custom_name.contains("boss");
                    b_boss
                        .cmp(&a_boss)
                        .then_with(|| b.hp.partial_cmp(&a.hp).unwrap_or(std::cmp::Ordering::Equal))
                        .then_with(|| a.dist.partial_cmp(&b.dist).unwrap_or(std::cmp::Ordering::Equal))
                });
                let target = &out_of_range[0];
                if route.underwater {
                    if chasing {
                        safe_force_stop_pathfinding(&bot);
                        chasing = false;
                    }
                    bot.look_at(target.pos);
                    if is_bot_in_water(&bot) {
                        if bot.position().y > target.pos.y + 0.55 {
                            bot.set_crouching(true);
                            bot.walk(WalkDirection::Forward);
                        } else {
                            bot.set_crouching(false);
                            if target.dist > 4.0 {
                                bot.sprint(SprintDirection::Forward);
                            } else {
                                bot.walk(WalkDirection::Forward);
                            }
                            if bot.position().y < target.pos.y - 0.4 {
                                bot.jump();
                            }
                        }
                    } else {
                        bot.set_crouching(false);
                        if target.dist > 4.0 {
                            bot.sprint(SprintDirection::Forward);
                        } else {
                            bot.walk(WalkDirection::Forward);
                        }
                        if has_step_obstacle_ahead(&bot, target.pos) {
                            bot.jump();
                        }
                    }
                    loop_delay = Duration::from_millis(90);
                } else {
                    if last_chase_at.elapsed() >= Duration::from_millis(750) || !chasing {
                        last_chase_at = Instant::now();
                        chasing = true;
                        let stop_radius = (farm.attack_range - 0.65).max(1.5) as f32;
                        bot.start_goto_with_opts(
                            RadiusGoal::new(target.pos, stop_radius),
                            PathfinderOpts::new()
                                .allow_mining(false)
                                .retry_on_no_path(false),
                        );
                    }
                    loop_delay = Duration::from_millis(150);
                }
            } else {
                // No attackable/chaseable target right now
                if chasing {
                    stop_pathfinding_clean(&bot).await;
                    chasing = false;
                }
                if route.underwater {
                    bot.set_crouching(false);
                    bot.walk(WalkDirection::None);
                }

                // Multi-boss rotation: detect when Boss has been defeated -> enter Post-Kill Wait (<= 1 min)!
                if is_multi && engaged_boss {
                    let holo_now = scan_boss_spawn_hologram(&bot, anchor_vec);
                    let holo_is_countdown = matches!(holo_now, BossHologramStatus::Countdown(_));
                    if holo_is_countdown {
                        let cd_since = *countdown_after_engage_since.get_or_insert_with(Instant::now);
                        if cd_since.elapsed() >= Duration::from_millis(1800) {
                            engaged_boss = false;
                            killed_boss_at = Some(Instant::now());
                            last_post_kill_log_at = Instant::now() - Duration::from_secs(60);
                            manager.log_acc(
                                &acc_id,
                                &username,
                                "success",
                                format!(
                                    "👹 Đã đánh xong {} — đợi thời gian hồi còn ≤ 1 phút rồi tự warp sang {}!",
                                    route.boss_map_label, next_route.boss_map_label
                                ),
                            );
                            loop_delay = Duration::from_millis(200);
                            continue;
                        }
                    } else {
                        countdown_after_engage_since = None;
                        if any_arena_mob_alive {
                            last_mob_seen_at = Instant::now();
                        } else if last_mob_seen_at.elapsed() >= Duration::from_millis(2500) {
                            engaged_boss = false;
                            killed_boss_at = Some(Instant::now());
                            last_post_kill_log_at = Instant::now() - Duration::from_secs(60);
                            manager.log_acc(
                                &acc_id,
                                &username,
                                "success",
                                format!(
                                    "👹 Đã đánh xong {} — quay về điểm mốc và đợi thời gian còn ≤ 1 phút rồi sang {}!",
                                    route.boss_map_label, next_route.boss_map_label
                                ),
                            );
                            loop_delay = Duration::from_millis(200);
                            continue;
                        }
                    }
                    loop_delay = Duration::from_millis(220);
                    continue;
                }

                if any_arena_mob_alive {
                    last_mob_seen_at = Instant::now();
                }

                let cur = bot.position();
                if cur.distance_to(anchor_vec) > 1.35
                    && last_mob_seen_at.elapsed() >= Duration::from_millis(800)
                {
                    if engaged_boss {
                        engaged_boss = false;
                        manager.log_acc(
                            &acc_id,
                            &username,
                            "success",
                            format!(
                                "👹 Đã đánh xong boss/quái — tự động quay về tọa độ ({:.2}, {:.1}, {:.2}) và chờ đợt tiếp...",
                                route.boss_anchor.x, route.boss_anchor.y, route.boss_anchor.z
                            ),
                        );
                    }
                    if route.underwater {
                        let _ = navigate_to_water_target(
                            &bot,
                            &manager,
                            &runner,
                            session_id,
                            route.boss_anchor,
                            1.3,
                            route.boss_map_label,
                            true,
                            true,
                        )
                        .await;
                    } else {
                        let _ = navigate_to_coord(
                            &bot,
                            &manager,
                            &runner,
                            session_id,
                            route.boss_anchor,
                            1.0,
                            route.boss_map_label,
                        )
                        .await;
                    }
                    loop_delay = Duration::from_millis(200);
                } else {
                    // Standing at boss anchor waiting for Boss to be ready -> NEVER skip before killing the Boss!
                    match scan_boss_spawn_hologram(&bot, anchor_vec) {
                        BossHologramStatus::Ready(txt) => {
                            if last_summon_jump_at.elapsed() >= Duration::from_secs(3) {
                                apply_bot_power_profile(&bot, &runner, 20, 20, 4);
                                bot.jump();
                                last_summon_jump_at = Instant::now();
                                last_fallback_jump_at = Instant::now();
                                manager.log_acc(
                                    &acc_id,
                                    &username,
                                    "success",
                                    format!(
                                        "👹 Phát hiện chữ [{txt}] tại điểm {} — tự động nhảy lên để spawn Boss!",
                                        route.boss_map_label
                                    ),
                                );
                                sleep(Duration::from_millis(280)).await;
                            }
                            loop_delay = Duration::from_millis(250);
                        }
                        BossHologramStatus::Countdown(txt) => {
                            last_fallback_jump_at = Instant::now();
                            if last_countdown_log_at.elapsed() >= Duration::from_secs(30) {
                                last_countdown_log_at = Instant::now();
                                if is_multi {
                                    manager.log_acc(
                                        &acc_id,
                                        &username,
                                        "system",
                                        format!(
                                            "⏳ {} chưa sẵn sàng ({txt}) — đứng đợi đánh xong Boss rồi mới đổi sang {}...",
                                            route.boss_map_label, next_route.boss_map_label
                                        ),
                                    );
                                } else {
                                    manager.log_acc(
                                        &acc_id,
                                        &username,
                                        "system",
                                        format!(
                                            "⏳ {} đang hồi sinh ({txt}) — chờ hiện [Sẵn sàng] để nhảy spawn Boss...",
                                            route.boss_map_label
                                        ),
                                    );
                                }
                            }
                            apply_bot_power_profile(&bot, &runner, 10, 10, 4);
                            loop_delay = Duration::from_millis(350);
                        }
                        BossHologramStatus::Unknown => {
                            if !initial_unknown_probe_done && arrived_at.elapsed() >= Duration::from_secs(4) {
                                initial_unknown_probe_done = true;
                                apply_bot_power_profile(&bot, &runner, 20, 20, 4);
                                bot.jump();
                                last_summon_jump_at = Instant::now();
                                last_fallback_jump_at = Instant::now();
                                sleep(Duration::from_millis(280)).await;
                            } else if last_fallback_jump_at.elapsed() >= Duration::from_secs(120) {
                                apply_bot_power_profile(&bot, &runner, 20, 20, 4);
                                bot.jump();
                                last_summon_jump_at = Instant::now();
                                last_fallback_jump_at = Instant::now();
                                manager.log_acc(
                                    &acc_id,
                                    &username,
                                    "system",
                                    format!(
                                        "👹 Chưa thấy chữ đếm ngược sau 2 phút — tự động nhảy lên kiểm tra spawn {}!",
                                        route.boss_map_label
                                    ),
                                );
                                sleep(Duration::from_millis(280)).await;
                            }
                            apply_bot_power_profile(&bot, &runner, 10, 10, 4);
                            loop_delay = Duration::from_millis(350);
                        }
                    }
                }
            }
        }

        if runner.is_session_valid(&bot, session_id) {
            bot.set_crouching(false);
            bot.walk(WalkDirection::None);
            disable_sprint(&bot);
        }
        stop_pathfinding_clean(&bot).await;

        if !advance_to_next
            || !is_multi
            || !runner.is_session_valid(&bot, session_id)
            || runner.is_task_cancelled()
        {
            break 'rotation;
        }

        route_idx = next_idx;
        rotated_from_prev = true;
        sleep(Duration::from_millis(450)).await;
    }

    if runner.is_session_valid(&bot, session_id) {
        bot.set_crouching(false);
        bot.set_jumping(false);
    }
    stop_pathfinding_clean(&bot).await;
    let mut rt = runner.inner.lock();
    if rt.session_id == session_id && !runner.is_task_cancelled() {
        rt.active_task_handle = None;
        if rt.phase == "boss_farming" {
            rt.boss_farm_map = None;
            rt.boss_farm_queue.clear();
            rt.phase = "online".to_string();
        }
    }
    drop(rt);
    manager.emit_state();
}

// ============================================================================
// DUNGEON ENGINE: MAP NOEL (10 STAGES + PARKOUR + BOSS)
// ============================================================================

const NOEL_STAGE_ANCHORS: [(u8, Coord, bool); 9] = [
    (1, Coord { x: 2028.4, y: 61.0, z: 14054.6 }, false),
    (2, Coord { x: 2061.822, y: 60.0, z: 14108.62 }, false),
    (3, Coord { x: 2030.44, y: 56.0, z: 14164.251 }, false),
    (4, Coord { x: 2073.565, y: 58.0, z: 14222.098 }, false),
    (5, Coord { x: 2138.132, y: 56.0, z: 14266.502 }, false),
    (6, Coord { x: 2138.132, y: 56.0, z: 14266.502 }, false),
    (7, Coord { x: 2171.877, y: 60.0, z: 14221.185 }, false),
    (8, Coord { x: 2208.489, y: 69.0, z: 14185.502 }, false),
    (9, Coord { x: 2228.809, y: 48.0, z: 14206.505 }, true),
];

const NOEL_PARKOUR_JUMPS: [(Coord, Coord); 7] = [
    (
        Coord { x: 2228.567, y: 47.0, z: 14192.236 },
        Coord { x: 2228.658, y: 47.0, z: 14188.3 },
    ),
    (
        Coord { x: 2230.458, y: 49.0, z: 14185.301 },
        Coord { x: 2230.535, y: 49.0, z: 14181.103 },
    ),
    (
        Coord { x: 2231.126, y: 49.0, z: 14177.781 },
        Coord { x: 2231.588, y: 49.0, z: 14174.3 },
    ),
    (
        Coord { x: 2231.631, y: 50.0, z: 14170.903 },
        Coord { x: 2231.548, y: 50.0, z: 14167.149 },
    ),
    (
        Coord { x: 2233.089, y: 50.0, z: 14163.958 },
        Coord { x: 2230.886, y: 50.0, z: 14160.503 },
    ),
    (
        Coord { x: 2233.359, y: 51.0, z: 14157.063 },
        Coord { x: 2233.545, y: 51.0, z: 14152.943 },
    ),
    (
        Coord { x: 2233.544, y: 51.0, z: 14149.671 },
        Coord { x: 2233.559, y: 51.0, z: 14146.348 },
    ),
];

const NOEL_BASE_SPAWN: Coord = Coord {
    x: 2000.5,
    y: 64.0,
    z: 14017.5,
};
const NOEL_BASE_CENTER_X: f64 = 2120.0;
const NOEL_BASE_CENTER_Z: f64 = 14140.0;

const NOEL_BOSS_COORD: Coord = Coord {
    x: 2237.585,
    y: 55.0,
    z: 14125.534,
};

fn shift_noel_coord(base: Coord, dx: f64, dz: f64) -> Coord {
    Coord {
        x: base.x + dx,
        y: base.y,
        z: base.z + dz,
    }
}

/// Computes the exact (ΔX, ΔZ) instance offset inside `minecraft:dungeon_world`.
/// LuckyVN tiles each Noel Dungeon instance on a 512/1024/2048/4096-block grid
/// (e.g. Instance #1 spawn ≈ (2000.5, 64, 14017.5), Instance #3 spawn ≈ (6096.5, 64, 14017.5) -> ΔX = +4096).
fn compute_noel_instance_offset(pos: Vec3, just_spawned: bool) -> (f64, f64) {
    let snap_512_x = ((pos.x - NOEL_BASE_CENTER_X) / 512.0).round() * 512.0;
    let snap_512_z = ((pos.z - NOEL_BASE_CENTER_Z) / 512.0).round() * 512.0;
    if just_spawned {
        let raw_dx = pos.x - NOEL_BASE_SPAWN.x;
        let raw_dz = pos.z - NOEL_BASE_SPAWN.z;
        let dx = if (raw_dx - snap_512_x).abs() <= 20.0 {
            snap_512_x
        } else {
            raw_dx.round()
        };
        let dz = if (raw_dz - snap_512_z).abs() <= 20.0 {
            snap_512_z
        } else {
            raw_dz.round()
        };
        (dx, dz)
    } else {
        (snap_512_x, snap_512_z)
    }
}

fn is_in_dungeon_dimension(bot: &Client) -> bool {
    bot.get_component::<azalea::world::InstanceName>()
        .is_some_and(|inst| inst.0.to_string().to_ascii_lowercase().contains("dungeon"))
}

fn is_in_noel_dungeon_area(pos: Vec3) -> bool {
    pos.z > 9000.0 && !is_at_hub(pos) && !is_on_map1_spawn_platform(pos)
}

fn is_currently_in_noel_dungeon(bot: &Client, runner: &Arc<AccountRunner>) -> bool {
    if is_in_dungeon_dimension(bot) {
        return true;
    }
    let pos = bot.position();
    if is_in_noel_dungeon_area(pos) {
        return true;
    }
    if is_at_hub(pos) || is_on_map1_spawn_platform(pos) {
        return false;
    }
    // If client explicitly reports a non-dungeon world name and is outside dungeon coords, we left dungeon
    if bot.get_component::<azalea::world::InstanceName>().is_some() {
        return false;
    }
    runner
        .inner
        .lock()
        .dungeon_bossbar_seen_at
        .is_some_and(|t| t.elapsed() < Duration::from_secs(18))
}

fn extract_leading_u32(s: &str) -> Option<u32> {
    let trimmed = s.trim_start();
    let digits: String = trimmed.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse::<u32>().ok()
    }
}

fn extract_trailing_u32(s: &str) -> Option<u32> {
    let trimmed = s.trim_end();
    let rev_digits: String = trimmed
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if rev_digits.is_empty() {
        None
    } else {
        let fwd: String = rev_digits.chars().rev().collect();
        fwd.parse::<u32>().ok()
    }
}

fn parse_dungeon_hud_text(raw: &str, source: &str, rt: &mut AccountRuntimeInner) -> bool {
    let clean = strip_mc_colors(raw);
    if clean.is_empty() {
        return false;
    }
    let norm = normalize_mc_font(&clean).to_lowercase();
    let mut changed = false;

    // 1. Parse "HOÀN TẤT KHU X!" (Title when stage X is cleared -> advance to stage X + 1!)
    for kw in ["hoàn tất khu ", "hoan tat khu ", "hoàn thành khu ", "hoan thanh khu "] {
        if let Some(idx) = norm.find(kw)
            && let Some(done_num) = extract_leading_u32(&norm[idx + kw.len()..])
            && (1..=10).contains(&done_num)
        {
            if done_num >= 10 {
                if !rt.dungeon_completed {
                    rt.dungeon_completed = true;
                    rt.dungeon_stage = Some(10);
                    rt.dungeon_stage_text = Some("🏆 Hoàn tất Dungeon Noel!".to_string());
                    rt.dungeon_stage_updated_at = Some(Instant::now());
                    changed = true;
                }
            } else {
                let next_stage = (done_num as u8) + 1;
                let prev = rt.dungeon_stage.unwrap_or(1);
                if next_stage > prev {
                    rt.dungeon_stage = Some(next_stage);
                    rt.dungeon_stage_updated_at = Some(Instant::now());
                    changed = true;
                }
            }
        }
    }

    // 2. Parse "Ải X/10" or "Ải X:" (from BossBar or Title) with strict word-boundary & delimiter checks
    //    so unrelated words like "giải 9" or "loại 10" can NEVER falsely skip stages!
    for kw in ["ải ", "ai "] {
        let mut search_from = 0usize;
        while let Some(rel) = norm[search_from..].find(kw) {
            let match_start = search_from + rel;
            let pos = match_start + kw.len();
            let boundary_ok = match_start == 0
                || norm[..match_start]
                    .chars()
                    .next_back()
                    .is_some_and(|c| !c.is_alphabetic());
            if boundary_ok
                && let Some(stage_num) = extract_leading_u32(&norm[pos..])
                && (1..=10).contains(&stage_num)
            {
                let rest = norm[pos..].trim_start();
                let after_digits = rest.trim_start_matches(|c: char| c.is_ascii_digit());
                let has_stage_delim = after_digits.starts_with("/10")
                    || after_digits.starts_with(':')
                    || after_digits.starts_with('/');
                if has_stage_delim {
                    let st = stage_num as u8;
                    let prev = rt.dungeon_stage.unwrap_or(0);
                    let is_authoritative_bb =
                        source == "bossbar" && after_digits.starts_with("/10");
                    if prev == 0 || st == prev + 1 || (is_authoritative_bb && st > prev) {
                        rt.dungeon_stage = Some(st);
                        rt.dungeon_stage_updated_at = Some(Instant::now());
                        changed = true;
                    }
                    break;
                }
            }
            search_from = pos;
        }
    }

    // 3. Parse enemy count ("14 enemies" or "(14 con)")
    for kw in [" enemies", " enemy", " con)"] {
        if let Some(idx) = norm.find(kw)
            && let Some(cnt) = extract_trailing_u32(&norm[..idx])
        {
            if rt.dungeon_enemies_left != Some(cnt) {
                rt.dungeon_enemies_left = Some(cnt);
                changed = true;
            }
            break;
        }
    }

    // 4. Victory / completion keywords
    if norm.contains("hoàn tất dungeon")
        || norm.contains("hoan tat dungeon")
        || norm.contains("hoàn thành dungeon")
        || norm.contains("hoan thanh dungeon")
        || norm.contains("chiến thắng dungeon")
        || norm.contains("chien thang dungeon")
    {
        if !rt.dungeon_completed {
            rt.dungeon_completed = true;
            rt.dungeon_stage_text = Some("🏆 Hoàn tất Dungeon Noel!".to_string());
            changed = true;
        }
    }

    // 5. Store readable BossBar text for live UI display
    if source == "bossbar"
        && (norm.contains("ải ")
            || norm.contains("ai ")
            || norm.contains("enemies")
            || norm.contains("left"))
    {
        if rt.dungeon_stage_text.as_deref() != Some(clean.as_str()) {
            rt.dungeon_stage_text = Some(clean);
            changed = true;
        }
    }

    changed
}

fn handle_dungeon_hud_packet(
    runner: &Arc<AccountRunner>,
    manager: &Arc<BotManager>,
    raw: &str,
    source: &str,
) {
    let clean = strip_mc_colors(raw);
    let norm = normalize_mc_font(&clean).to_lowercase();
    let looks_like_dungeon_bossbar = source == "bossbar"
        && ((norm.contains("ải ") || norm.contains("ai ")) && norm.contains("/10")
            || (norm.contains("enemies") && norm.contains("left")));

    let should_emit = {
        let mut rt = runner.inner.lock();
        if looks_like_dungeon_bossbar {
            rt.dungeon_bossbar_seen_at = Some(Instant::now());
        }
        let in_dungeon_mode = rt.phase == "dungeon" || rt.dungeon_map.is_some();
        if !in_dungeon_mode && !looks_like_dungeon_bossbar {
            false
        } else {
            let changed = parse_dungeon_hud_text(raw, source, &mut rt);
            if in_dungeon_mode
                && changed
                && rt.last_score_emit.elapsed() >= Duration::from_millis(900)
            {
                rt.last_score_emit = Instant::now();
                true
            } else {
                false
            }
        }
    };
    if should_emit {
        manager.emit_state();
    }
}

fn is_valid_dungeon_entity(
    ent: &NearbyEntity,
    bot_entity: azalea::ecs::entity::Entity,
    anchor: Vec3,
    max_radius: f64,
) -> bool {
    if ent.entity == bot_entity || ent.is_dead || ent.hp <= 0.0 {
        return false;
    }
    if matches!(
        ent.kind.as_str(),
        "player"
            | "armor_stand"
            | "villager"
            | "wandering_trader"
            | "interaction"
            | "item"
            | "experience_orb"
            | "item_frame"
            | "glow_item_frame"
            | "painting"
            | "leash_knot"
            | "marker"
            | "text_display"
            | "item_display"
            | "block_display"
    ) {
        return false;
    }
    let dx = ent.pos.x - anchor.x;
    let dz = ent.pos.z - anchor.z;
    let dy = (ent.pos.y - anchor.y).abs();
    (dx * dx + dz * dz).sqrt() <= max_radius && dy <= 9.5
}

fn is_glass_pane_stack(stack: &ItemStack) -> bool {
    if stack.is_empty() {
        return true;
    }
    let id = kind_path(stack.kind());
    if id == "barrier" {
        return true;
    }
    let is_pane = id.ends_with("_stained_glass_pane") || id == "glass_pane";
    if !is_pane {
        return false;
    }
    // Colored / named glass panes with real label or lore ARE clickable buttons
    // (e.g. lime_stained_glass_pane "Vào Dungeon" or difficulty selectors).
    let has_lore = stack.get_component::<Lore>().is_some_and(|l| {
        l.lines
            .iter()
            .any(|ln| !strip_mc_colors(&ln.to_string()).trim().is_empty())
    });
    if has_lore {
        return false;
    }
    let custom_text = stack
        .get_component::<CustomName>()
        .map(|c| strip_mc_colors(&c.name.to_string()))
        .unwrap_or_default();
    let trimmed = custom_text.trim();
    trimmed.is_empty()
        || trimmed
            .chars()
            .all(|c| matches!(c, ' ' | '-' | '_' | '=' | '.' | '•' | '▪' | '▬'))
}

fn item_matches_dungeon_enter(stack: &ItemStack) -> bool {
    if is_glass_pane_stack(stack) {
        return false;
    }
    let lines = collect_stack_text_lines(stack);
    let title = lines
        .first()
        .map(|s| normalize_mc_font(s).to_lowercase())
        .unwrap_or_default();
    if title.is_empty() {
        return false;
    }
    if title.contains("độ khó")
        || title.contains("do kho")
        || title.contains("difficulty")
        || title.contains("đóng")
        || title.contains("quay lại")
    {
        return false;
    }
    [
        "vào dungeon",
        "vao dungeon",
        "vào phó bản",
        "vao pho ban",
        "vào ngay",
        "vao ngay",
        "vào map",
        "vao map",
        "vào ải",
        "vao ai",
        "vào chơi",
        "vao choi",
        "bắt đầu",
        "bat dau",
        "tham gia",
        "xác nhận",
        "xac nhan",
        "khởi hành",
        "khoi hanh",
        "chiến đấu",
        "chien dau",
        "enter",
        "start",
        "join",
        "play",
    ]
    .iter()
    .any(|kw| title.contains(kw))
}

fn describe_stack_short(stack: &ItemStack) -> String {
    if stack.is_empty() {
        return "(trống)".to_string();
    }
    let lines = collect_stack_text_lines(stack);
    if let Some(first) = lines.first()
        && !first.trim().is_empty()
    {
        return first.trim().to_string();
    }
    kind_path(stack.kind()).to_string()
}

fn find_dungeon_enter_slot(all: &[ItemStack], preferred_0based: usize) -> (usize, String) {
    let p_start = all.len().saturating_sub(36);
    let container_slots = &all[..p_start.min(all.len())];
    let desc = |idx: usize| -> String {
        container_slots
            .get(idx)
            .map(describe_stack_short)
            .unwrap_or_else(|| "(ngoài khung)".to_string())
    };

    // 1. Exact title match on preferred slot #23 (0-based 22)
    if container_slots
        .get(preferred_0based)
        .is_some_and(item_matches_dungeon_enter)
    {
        return (preferred_0based, desc(preferred_0based));
    }
    // 2. Exact title match on 0-based 23 (1-based #24)
    if preferred_0based == 22usize
        && container_slots
            .get(23usize)
            .is_some_and(item_matches_dungeon_enter)
    {
        return (23usize, desc(23usize));
    }
    // 3. Trust slot #23 (0-based 22) directly if it has a real non-filler item
    if container_slots
        .get(preferred_0based)
        .is_some_and(|s| !is_glass_pane_stack(s))
    {
        return (preferred_0based, desc(preferred_0based));
    }
    // 4. Otherwise search whole container for an explicit Enter/Start title
    for (i, s) in container_slots.iter().enumerate() {
        if item_matches_dungeon_enter(s) {
            return (i, desc(i));
        }
    }
    // 5. Fallback to 0-based 23 if non-filler
    if preferred_0based == 22usize
        && container_slots
            .get(23usize)
            .is_some_and(|s| !is_glass_pane_stack(s))
    {
        return (23usize, desc(23usize));
    }
    (preferred_0based, desc(preferred_0based))
}

fn summarize_dungeon_container_slots(all: &[ItemStack]) -> String {
    let p_start = all.len().saturating_sub(36);
    let mut parts = Vec::new();
    for (i, s) in all.iter().take(p_start).enumerate() {
        if is_glass_pane_stack(s) {
            continue;
        }
        parts.push(format!("#{}: {}", i + 1, describe_stack_short(s)));
    }
    if parts.is_empty() {
        "không có vật phẩm nào".to_string()
    } else {
        parts.join(" | ")
    }
}

/// Probes the live platform behind `takeoff` to determine safe sprint run-up distance
/// AND probes forward from `takeoff` along `(ux, uz)` to locate the exact physical block edge.
fn probe_parkour_runup_and_edge(
    bot: &Client,
    takeoff: Coord,
    landing: Coord,
) -> (Vec3, Vec3, f64, f64) {
    let dx = landing.x - takeoff.x;
    let dz = landing.z - takeoff.z;
    let hlen = (dx * dx + dz * dz).sqrt().max(0.01);
    let ux = dx / hlen;
    let uz = dz / hlen;
    let ty = takeoff.y.floor() as i32;

    let world = bot.world();
    let guard = world.read();

    let has_safe_floor_at = |x: f64, z: f64| -> bool {
        let bp = BlockPos::new(x.floor() as i32, ty, z.floor() as i32);
        if !is_dry_standable_at(&guard, bp) {
            return false;
        }
        for (ox, oz) in [(-0.22, -0.22), (0.22, -0.22), (-0.22, 0.22), (0.22, 0.22)] {
            let fbp = BlockPos::new((x + ox).floor() as i32, ty - 1, (z + oz).floor() as i32);
            if !guard
                .get_block_state(fbp)
                .is_some_and(is_solid_blocking_state)
            {
                return false;
            }
        }
        true
    };

    let mut best_back = 0.0_f64;
    let mut step = 0.20_f64;
    while step <= 2.05 {
        let rx = takeoff.x - ux * step;
        let rz = takeoff.z - uz * step;
        if has_safe_floor_at(rx, rz) {
            best_back = step;
        } else {
            break;
        }
        step += 0.20;
    }
    let safe_back = (best_back - 0.15).max(0.0);
    let runup = Vec3::new(takeoff.x - ux * safe_back, takeoff.y, takeoff.z - uz * safe_back);

    let mut edge_fwd = 0.0_f64;
    let mut fstep = 0.10_f64;
    while fstep <= 1.45 {
        let fx = takeoff.x + ux * fstep;
        let fz = takeoff.z + uz * fstep;
        let fbp = BlockPos::new(fx.floor() as i32, ty - 1, fz.floor() as i32);
        if guard
            .get_block_state(fbp)
            .is_some_and(is_solid_blocking_state)
        {
            edge_fwd = fstep;
        } else {
            break;
        }
        fstep += 0.10;
    }
    let edge = Vec3::new(takeoff.x + ux * edge_fwd, takeoff.y, takeoff.z + uz * edge_fwd);

    (runup, edge, ux, uz)
}

/// Precision sprint-runup + edge-triggered parkour jump from `takeoff` to `landing`.
#[allow(clippy::too_many_arguments)]
async fn execute_parkour_sprint_jump(
    bot: &Client,
    manager: &Arc<BotManager>,
    runner: &Arc<AccountRunner>,
    session_id: u64,
    takeoff: Coord,
    landing: Coord,
    jump_num: usize,
) -> bool {
    let takeoff_vec = takeoff.to_vec3();
    let landing_vec = landing.to_vec3();

    {
        let p = bot.position();
        let h_land = ((p.x - landing_vec.x).powi(2) + (p.z - landing_vec.z).powi(2)).sqrt();
        if h_land <= 1.25 && (p.y - landing_vec.y).abs() <= 0.9 {
            return true;
        }
    }

    {
        let p = bot.position();
        let h_take = ((p.x - takeoff_vec.x).powi(2) + (p.z - takeoff_vec.z).powi(2)).sqrt();
        if h_take > 0.70 || (p.y - takeoff_vec.y).abs() > 0.85 {
            let label = format!("điểm lấy đà Parkour #{jump_num}");
            let _ = navigate_to_coord(bot, manager, runner, session_id, takeoff, 0.50, &label).await;
            if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
                return false;
            }
        }
    }

    stop_pathfinding_clean(bot).await;
    apply_bot_power_profile(bot, runner, 30, 20, 4);

    let (runup_vec, edge_vec, ux, uz) = probe_parkour_runup_and_edge(bot, takeoff, landing);
    let back_len = ((runup_vec.x - takeoff_vec.x).powi(2) + (runup_vec.z - takeoff_vec.z).powi(2)).sqrt();

    if back_len >= 0.35 {
        let align_started = Instant::now();
        while align_started.elapsed() < Duration::from_millis(1400) {
            if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
                bot.walk(WalkDirection::None);
                disable_sprint(bot);
                return false;
            }
            let p = bot.position();
            if p.y < takeoff_vec.y - 0.8 {
                bot.walk(WalkDirection::None);
                disable_sprint(bot);
                return false;
            }
            let hr = ((p.x - runup_vec.x).powi(2) + (p.z - runup_vec.z).powi(2)).sqrt();
            if hr <= 0.25 {
                break;
            }
            bot.look_at(Vec3::new(runup_vec.x, p.y + 1.62, runup_vec.z));
            bot.walk(WalkDirection::Forward);
            sleep(Duration::from_millis(30)).await;
        }
        bot.walk(WalkDirection::None);
        disable_sprint(bot);
    }

    sleep(Duration::from_millis(120)).await;
    if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
        return false;
    }
    let aim_start = bot.position();
    bot.look_at(Vec3::new(landing_vec.x, aim_start.y + 1.62, landing_vec.z));
    sleep(Duration::from_millis(70)).await;

    let min_safe_y = takeoff_vec.y.min(landing_vec.y) - 2.2;
    let jump_started = Instant::now();
    let mut jumped = false;
    let mut jumped_at = Instant::now();
    let mut landed_ok = false;

    bot.sprint(SprintDirection::Forward);

    while jump_started.elapsed() < Duration::from_millis(2000) {
        if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
            break;
        }
        let pos = bot.position();
        if pos.y < min_safe_y {
            break;
        }

        let on_ground = bot
            .get_component::<azalea::entity::Physics>()
            .is_some_and(|p| p.on_ground());
        let horiz_land = ((pos.x - landing_vec.x).powi(2) + (pos.z - landing_vec.z).powi(2)).sqrt();

        bot.look_at(Vec3::new(landing_vec.x, pos.y + 1.62, landing_vec.z));
        bot.sprint(SprintDirection::Forward);

        if !jumped {
            let s_edge = (pos.x - edge_vec.x) * ux + (pos.z - edge_vec.z) * uz;
            let ahead_empty = {
                let fx = pos.x + ux * 0.30;
                let fz = pos.z + uz * 0.30;
                let fbp = BlockPos::new(
                    fx.floor() as i32,
                    takeoff.y.floor() as i32 - 1,
                    fz.floor() as i32,
                );
                let world = bot.world();
                let guard = world.read();
                !guard
                    .get_block_state(fbp)
                    .is_some_and(is_solid_blocking_state)
            };
            if on_ground && (s_edge >= -0.14 || (ahead_empty && s_edge >= -0.45)) {
                bot.jump();
                jumped = true;
                jumped_at = Instant::now();
            }
        } else if jumped_at.elapsed() >= Duration::from_millis(220) {
            if horiz_land <= 0.72 && pos.y >= landing_vec.y - 0.65 {
                bot.walk(WalkDirection::None);
                disable_sprint(bot);
                sleep(Duration::from_millis(160)).await;
                let settled = bot.position();
                let sh = ((settled.x - landing_vec.x).powi(2)
                    + (settled.z - landing_vec.z).powi(2))
                .sqrt();
                if settled.y >= landing_vec.y - 0.85 && sh <= 1.85 {
                    landed_ok = true;
                }
                break;
            }
            if on_ground && horiz_land <= 1.65 && pos.y >= landing_vec.y - 0.65 {
                bot.walk(WalkDirection::None);
                disable_sprint(bot);
                sleep(Duration::from_millis(140)).await;
                let settled = bot.position();
                if settled.y >= landing_vec.y - 0.85 {
                    landed_ok = true;
                }
                break;
            }
        }

        sleep(Duration::from_millis(20)).await;
    }

    bot.walk(WalkDirection::None);
    disable_sprint(bot);
    landed_ok
}

fn spawn_dungeon_task(
    bot: Client,
    manager: Arc<BotManager>,
    runner: Arc<AccountRunner>,
    session_id: u64,
    difficulty_clicks: Vec<DungeonClickStep>,
    live_prepared: bool,
    confirm_slot: usize,
) {
    let (was_server_ac, prev_stage, prev_stage_text, prev_bossbar_recent) = {
        let rt = runner.inner.lock();
        let recent_bb = rt
            .dungeon_bossbar_seen_at
            .is_some_and(|t| t.elapsed() < Duration::from_secs(20));
        (
            rt.autoclick_sent && !rt.autoclick_need_block,
            rt.dungeon_stage,
            rt.dungeon_stage_text.clone(),
            recent_bb,
        )
    };
    let already_inside = is_in_dungeon_dimension(&bot)
        || is_in_noel_dungeon_area(bot.position())
        || (prev_bossbar_recent
            && !is_at_hub(bot.position())
            && !is_on_map1_spawn_platform(bot.position()));

    runner.cancel_active_task();
    runner.task_cancelled.store(false, Ordering::SeqCst);
    {
        let mut rt = runner.inner.lock();
        if rt.session_id != session_id {
            return;
        }
        rt.manual_idle = false;
        rt.dungeon_map = Some("noel".to_string());
        if already_inside {
            // Only resume mid-run if a fresh BossBar explicitly reported stage 1..=10; otherwise ALWAYS start at Stage 1!
            let start_stage = if prev_bossbar_recent {
                prev_stage.unwrap_or(1).clamp(1, 10)
            } else {
                1
            };
            rt.dungeon_stage = Some(start_stage);
            rt.dungeon_stage_text =
                prev_stage_text.or_else(|| Some(format!("❄ Ải {start_stage}/10")));
        } else {
            rt.dungeon_stage = Some(1);
            rt.dungeon_stage_text = Some("❄ Đang vào Dungeon Noel...".to_string());
        }
        rt.dungeon_enemies_left = None;
        rt.dungeon_completed = false;
        rt.dungeon_stage_updated_at = Some(Instant::now());
        rt.phase = "dungeon".to_string();
    }
    manager.emit_state();

    let mgr = Arc::clone(&manager);
    let rnr = Arc::clone(&runner);
    let handle = tokio::spawn(async move {
        run_noel_dungeon_flow(
            bot,
            mgr,
            rnr,
            session_id,
            was_server_ac,
            difficulty_clicks,
            live_prepared,
            confirm_slot,
        )
        .await;
    });
    runner.inner.lock().active_task_handle = Some(handle);
}

/// Wait cleanly if the bot is dead in Dungeon (LuckyVN auto-respawns at Checkpoint in ~5s).
/// Returns `false` if session ended/cancelled/left Dungeon.
async fn wait_dungeon_checkpoint_respawn(
    bot: &Client,
    runner: &Arc<AccountRunner>,
    session_id: u64,
) -> bool {
    let is_dead_now = bot.get_component::<Dead>().is_some()
        || bot.get_component::<Health>().is_some_and(|h| *h <= 0.0);
    if !is_dead_now {
        return true;
    }
    stop_pathfinding_clean(bot).await;
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        sleep(Duration::from_millis(200)).await;
        if !runner.is_session_valid(bot, session_id)
            || runner.is_task_cancelled()
            || !is_currently_in_noel_dungeon(bot, runner)
        {
            return false;
        }
        let still_dead = bot.get_component::<Dead>().is_some()
            || bot.get_component::<Health>().is_some_and(|h| *h <= 0.0);
        if !still_dead {
            sleep(Duration::from_millis(350)).await;
            return true;
        }
    }
    runner.is_session_valid(bot, session_id)
        && !runner.is_task_cancelled()
        && is_currently_in_noel_dungeon(bot, runner)
}

/// Fast self-defense pulse during Dungeon travel:
/// - Immediately fires sword skill aimed at mob torso the moment ANY mob enters skill range
/// - Slashes ALL mobs within attack range at high speed without stopping pathfinding
fn dungeon_travel_self_defense(
    bot: &Client,
    farm: &FarmSettings,
    last_skill_at: &mut Instant,
    last_attack_at: &mut Instant,
    had_recent_mob: &mut bool,
) {
    let living = safe_nearest_entities::<(
        With<AbstractLiving>,
        Without<EntityPlayer>,
        Without<ArmorStand>,
        Without<Dead>,
    )>(bot);

    let bot_pos = bot.position();
    let attack_range = farm.attack_range.clamp(3.0, 6.0).max(4.4);
    let skill_scan_range = farm.skill_range.clamp(4.0, 32.0).max(attack_range + 4.0);

    let mut in_range: Vec<NearbyEntity> = Vec::new();
    let mut nearest_skill: Option<NearbyEntity> = None;

    for ent in living {
        if !is_valid_dungeon_entity(&ent, bot.entity, bot_pos, skill_scan_range + 2.0) {
            continue;
        }
        if (ent.pos.y - bot_pos.y).abs() > 5.5 {
            continue;
        }
        if ent.dist <= skill_scan_range
            && nearest_skill.as_ref().is_none_or(|n| ent.dist < n.dist)
        {
            nearest_skill = Some(ent.clone());
        }
        if ent.dist <= attack_range {
            in_range.push(ent);
        }
    }

    if let Some(skill_target) = nearest_skill {
        let fresh_encounter = !*had_recent_mob;
        *had_recent_mob = true;
        if farm.auto_skill && is_holding_sword(bot) {
            let base_cd = farm.skill_cooldown_secs.clamp(0.25, 120.0).min(2.0);
            let effective_cd = if fresh_encounter {
                base_cd.min(0.6)
            } else {
                base_cd
            };
            if last_skill_at.elapsed() >= Duration::from_secs_f64(effective_cd) {
                let torso = Vec3::new(
                    skill_target.pos.x,
                    skill_target.pos.y + 0.95,
                    skill_target.pos.z,
                );
                right_click_held_item_at(bot, Some(torso));
                *last_skill_at = Instant::now();
            }
        }
    } else {
        *had_recent_mob = false;
    }

    if !in_range.is_empty() {
        let fast_aps = farm.attacks_per_sec.max(12.0).clamp(12.0, 20.0);
        let min_interval = Duration::from_secs_f64(1.0 / fast_aps);
        if last_attack_at.elapsed() >= min_interval {
            for target in in_range {
                bot.attack(target.entity);
            }
            *last_attack_at = Instant::now();
        }
    }
}

/// Precision Dungeon stage navigator (replaces generic 36m lateral-escape pathing!):
/// - Keeps `view_distance = 10` (160m) so entire 50-80m bridges/stairs stay loaded
/// - NEVER does 36m sideways escapes or Y-ignoring XZGoal that drop off narrow Dungeon stairs
/// - Self-defends (instant sword skill + full-AoE slash) against mobs blocking the stairs while moving
/// - Gracefully handles LuckyVN Checkpoint respawn without abandoning the stage
#[allow(clippy::too_many_arguments)]
async fn navigate_dungeon_stage(
    bot: &Client,
    manager: &Arc<BotManager>,
    runner: &Arc<AccountRunner>,
    session_id: u64,
    current_stage: u8,
    dest: Coord,
    arrival_radius: f64,
    label: &str,
    allow_high_drop: bool,
    is_boss_stage: bool,
    last_skill_at: &mut Instant,
    last_attack_at: &mut Instant,
) -> bool {
    apply_bot_power_profile(bot, runner, 30, 20, 10);
    bot.set_anti_knockback(true, 0.0, 0.0);
    stop_pathfinding_clean(bot).await;

    let target_vec = dest.to_vec3();
    let raw_target_block = dest.to_block_pos();
    let resolve_target_block = || {
        use azalea::physics::collision::BlockWithShape;
        let w = bot.world();
        let g = w.read();
        if g.get_block_state(raw_target_block)
            .is_some_and(|st| st.is_collision_shape_full())
        {
            raw_target_block.up(1)
        } else {
            raw_target_block
        }
    };
    let target_block = resolve_target_block();
    let acc_meta = manager.get_account(&runner.account_id);

    // Wait briefly (up to 1.2s) for chunks along the bridge toward `dest` to stream in
    {
        let init_pos = bot.position();
        let dist0 = init_pos.distance_to(target_vec);
        if dist0 > 8.0 {
            let dx = target_vec.x - init_pos.x;
            let dz = target_vec.z - init_pos.z;
            let hlen = (dx * dx + dz * dz).sqrt().max(0.1);
            let probe_d = hlen.min(36.0);
            let probe_bp = BlockPos::new(
                (init_pos.x + (dx / hlen) * probe_d).floor() as i32,
                dest.y.floor() as i32,
                (init_pos.z + (dz / hlen) * probe_d).floor() as i32,
            );
            let wait_dl = Instant::now() + Duration::from_millis(1200);
            while Instant::now() < wait_dl {
                if !runner.is_session_valid(bot, session_id)
                    || runner.is_task_cancelled()
                    || !is_currently_in_noel_dungeon(bot, runner)
                {
                    return false;
                }
                if is_chunk_loaded_at(bot, target_block) || is_chunk_loaded_at(bot, probe_bp) {
                    break;
                }
                sleep(Duration::from_millis(80)).await;
            }
        }
    }

    let make_opts = |min_s: u64, max_s: u64| {
        let opts = PathfinderOpts::new()
            .allow_mining(false)
            .retry_on_no_path(false)
            .min_timeout(PathfinderTimeout::Time(Duration::from_secs(min_s)))
            .max_timeout(PathfinderTimeout::Time(Duration::from_secs(max_s)));
        if allow_high_drop {
            opts.successors_fn(dungeon_noel_high_drop_move)
        } else {
            opts.successors_fn(dungeon_noel_move)
        }
    };

    let mut recovery_mode: u8 = 0;
    let mut had_recent_mob = false;
    let mut last_repath_log = Instant::now() - Duration::from_secs(30);

    loop {
        if !runner.is_session_valid(bot, session_id)
            || runner.is_task_cancelled()
            || !is_currently_in_noel_dungeon(bot, runner)
        {
            stop_pathfinding_clean(bot).await;
            return false;
        }
        if !wait_dungeon_checkpoint_respawn(bot, runner, session_id).await {
            return false;
        }

        let (hud_stage, hud_completed) = {
            let rt = runner.inner.lock();
            (rt.dungeon_stage.unwrap_or(current_stage), rt.dungeon_completed)
        };
        if hud_completed || (!is_boss_stage && hud_stage > current_stage) {
            stop_pathfinding_clean(bot).await;
            return true;
        }

        let pos = bot.position();
        let horiz = ((pos.x - target_vec.x).powi(2) + (pos.z - target_vec.z).powi(2)).sqrt();
        let dy = (pos.y - target_vec.y).abs();
        if horiz <= arrival_radius && dy <= 2.4 {
            stop_pathfinding_clean(bot).await;
            return true;
        }

        // Launch clean Baritone path strictly toward `dest` (generous min_timeout so A* solves
        // curved bridges completely instead of returning a partial dead-end path down cliff cones!)
        let live_target_block = resolve_target_block();
        match recovery_mode {
            0 => {
                bot.start_goto_with_opts(BlockPosGoal(live_target_block), make_opts(5, 14));
            }
            1 => {
                bot.start_goto_with_opts(
                    RadiusGoal::new(target_vec, arrival_radius.max(1.8) as f32),
                    make_opts(6, 16),
                );
            }
            2 => {
                bot.start_goto_with_opts(BlockPosGoal(live_target_block), make_opts(8, 20));
            }
            _ => {
                bot.start_goto_with_opts(
                    RadiusGoal::new(target_vec, arrival_radius.max(2.6) as f32),
                    make_opts(7, 18),
                );
            }
        }

        let mut progress_anchor = pos;
        let mut last_progress_at = Instant::now();
        let leg_start = Instant::now();
        let max_leg_dur = Duration::from_secs(30);
        let mut best_leg_dist = pos.distance_to(target_vec);

        while leg_start.elapsed() < max_leg_dur {
            sleep(Duration::from_millis(55)).await;
            if !runner.is_session_valid(bot, session_id)
                || runner.is_task_cancelled()
                || !is_currently_in_noel_dungeon(bot, runner)
            {
                stop_pathfinding_clean(bot).await;
                return false;
            }

            let is_dead = bot.get_component::<Dead>().is_some()
                || bot.get_component::<Health>().is_some_and(|h| *h <= 0.0);
            if is_dead {
                break;
            }

            let (hs, hc) = {
                let rt = runner.inner.lock();
                (rt.dungeon_stage.unwrap_or(current_stage), rt.dungeon_completed)
            };
            if hc || (!is_boss_stage && hs > current_stage) {
                stop_pathfinding_clean(bot).await;
                return true;
            }

            let cur = bot.position();
            let cur_h = ((cur.x - target_vec.x).powi(2) + (cur.z - target_vec.z).powi(2)).sqrt();
            let cur_dy = (cur.y - target_vec.y).abs();
            if cur_h <= arrival_radius && cur_dy <= 2.4 {
                stop_pathfinding_clean(bot).await;
                return true;
            }

            // Instant sword skill + full-AoE slash while walking up stairs/bridges!
            let farm = manager.get_settings().farm;
            dungeon_travel_self_defense(bot, &farm, last_skill_at, last_attack_at, &mut had_recent_mob);

            let cur_d = cur.distance_to(target_vec);
            if cur_d + 1.0 < best_leg_dist {
                best_leg_dist = cur_d;
                recovery_mode = 0;
            }
            if cur.distance_to(progress_anchor) >= 0.75 {
                progress_anchor = cur;
                last_progress_at = Instant::now();
            }

            if bot.is_goto_target_reached() && leg_start.elapsed() >= Duration::from_millis(450) {
                break;
            }
            let stall_limit = Duration::from_secs(12);
            if last_progress_at.elapsed() >= stall_limit {
                break;
            }
        }

        stop_pathfinding_clean(bot).await;
        let after = bot.position();
        let after_d = after.distance_to(target_vec);
        if after_d + 1.5 < pos.distance_to(target_vec) {
            recovery_mode = 0;
        } else {
            recovery_mode = (recovery_mode + 1) % 4;
            if last_repath_log.elapsed() >= Duration::from_secs(12)
                && let Some(ref acc) = acc_meta
            {
                last_repath_log = Instant::now();
                let (feet_id, below_id) = {
                    let bp = BlockPos::new(
                        after.x.floor() as i32,
                        after.y.floor() as i32,
                        after.z.floor() as i32,
                    );
                    let w = bot.world();
                    let g = w.read();
                    let f = g
                        .get_block_state(bp)
                        .map(|s| Box::<dyn azalea::block::BlockTrait>::from(s).id().to_string())
                        .unwrap_or_else(|| "none".to_string());
                    let b = g
                        .get_block_state(bp.down(1))
                        .map(|s| Box::<dyn azalea::block::BlockTrait>::from(s).id().to_string())
                        .unwrap_or_else(|| "none".to_string());
                    (f, b)
                };
                manager.log_acc(
                    &acc.id,
                    &acc.username,
                    "system",
                    format!(
                        "❄ Đang tính lại đường tới {label} (còn {:.1}m • tại {:.1}, {:.1}, {:.1} • block chân: {feet_id} / dưới: {below_id})...",
                        after_d, after.x, after.y, after.z
                    ),
                );
            }
        }
        sleep(Duration::from_millis(120)).await;
    }
}

/// Runs ultra-fast full-AoE Kill Aura (hits ALL mobs in attack range!) + instant aimed Sword Skill
/// + cliff-safe Dungeon Chase at `anchor` until `rt.dungeon_stage > current_stage` or `rt.dungeon_completed`.
#[allow(clippy::too_many_arguments)]
async fn run_dungeon_stage_combat(
    bot: &Client,
    manager: &Arc<BotManager>,
    runner: &Arc<AccountRunner>,
    session_id: u64,
    acc_id: &str,
    username: &str,
    current_stage: u8,
    anchor: Coord,
    is_boss_stage: bool,
    allow_high_drop: bool,
    last_skill_at: &mut Instant,
    last_attack_at: &mut Instant,
) -> bool {
    let anchor_vec = anchor.to_vec3();
    let mut last_equip_check = Instant::now() - Duration::from_secs(10);
    let mut last_chase_at = Instant::now() - Duration::from_secs(10);
    let mut last_chase_target: Option<Vec3> = None;
    let mut last_mob_seen_at = Instant::now();
    let mut had_mob_last_tick = false;
    let mut chasing = false;
    let mut loop_delay = Duration::from_millis(50);

    apply_bot_power_profile(bot, runner, 30, 20, 10);
    bot.set_anti_knockback(true, 0.0, 0.0);

    loop {
        sleep(loop_delay).await;
        if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
            stop_pathfinding_clean(bot).await;
            return false;
        }

        if !is_currently_in_noel_dungeon(bot, runner) {
            stop_pathfinding_clean(bot).await;
            return false;
        }

        if !wait_dungeon_checkpoint_respawn(bot, runner, session_id).await {
            return false;
        }

        let (hud_stage, hud_completed) = {
            let rt = runner.inner.lock();
            (rt.dungeon_stage.unwrap_or(current_stage), rt.dungeon_completed)
        };
        if hud_completed {
            stop_pathfinding_clean(bot).await;
            return true;
        }
        if !is_boss_stage && hud_stage > current_stage {
            stop_pathfinding_clean(bot).await;
            return true;
        }

        let has_open_gui = bot
            .get_component::<Inventory>()
            .is_some_and(|inv| inv.id != 0);
        if has_open_gui {
            loop_delay = Duration::from_millis(250);
            continue;
        }

        let farm = manager.get_settings().farm;

        if farm.auto_equip_weapon && last_equip_check.elapsed() >= Duration::from_millis(4500) {
            last_equip_check = Instant::now();
            if let Some(wname) = equip_strongest_weapon(bot).await {
                let changed = {
                    let mut rt = runner.inner.lock();
                    if rt.farm_weapon.as_deref() != Some(wname.as_str()) {
                        rt.farm_weapon = Some(wname.clone());
                        true
                    } else {
                        false
                    }
                };
                if changed {
                    manager.log_acc(
                        acc_id,
                        username,
                        "system",
                        format!("❄ Dungeon: đã trang bị vũ khí mạnh nhất [{wname}]."),
                    );
                    manager.emit_state();
                }
            }
        }

        let chase_range = farm.dungeon_chase_range.clamp(4.0, 45.0);
        let arena_radius = chase_range.max(18.0) + 8.0;
        let bot_pos = bot.position();

        // If bot respawned at Checkpoint or drifted far outside this stage's arena -> walk directly back to `anchor`!
        let dist_to_anchor = bot_pos.distance_to(anchor_vec);
        if dist_to_anchor > chase_range + 6.0 {
            chasing = false;
            let label = format!("Ải {current_stage} Dungeon Noel");
            let ok = navigate_dungeon_stage(
                bot,
                manager,
                runner,
                session_id,
                current_stage,
                anchor,
                2.0,
                &label,
                allow_high_drop,
                is_boss_stage,
                last_skill_at,
                last_attack_at,
            )
            .await;
            if !ok {
                return false;
            }
            loop_delay = Duration::from_millis(50);
            continue;
        }

        let attack_range = farm.attack_range.clamp(3.0, 6.0).max(4.4);
        let skill_scan_range = farm.skill_range.clamp(4.0, 32.0).max(attack_range + 4.0);

        let living = safe_nearest_entities::<(
            With<AbstractLiving>,
            Without<EntityPlayer>,
            Without<ArmorStand>,
            Without<Dead>,
        )>(bot);

        let mut in_range: Vec<NearbyEntity> = Vec::new();
        let mut out_of_range: Vec<NearbyEntity> = Vec::new();
        let mut nearest_skill: Option<NearbyEntity> = None;

        for ent in living {
            if !is_valid_dungeon_entity(&ent, bot.entity, anchor_vec, arena_radius) {
                continue;
            }
            if farm.auto_skill
                && ent.dist <= skill_scan_range
                && nearest_skill.as_ref().is_none_or(|n| ent.dist < n.dist)
            {
                nearest_skill = Some(ent.clone());
            }
            if ent.dist <= attack_range {
                in_range.push(ent);
            } else if farm.dungeon_auto_chase
                && ent.dist <= chase_range
                && (ent.pos.y - bot_pos.y).abs() <= 5.5
            {
                out_of_range.push(ent);
            }
        }

        // Instant zero-lag aimed Sword Skill ("gặp quái là xài skill")!
        if farm.auto_skill
            && let Some(skill_target) = nearest_skill
        {
            let fresh_pack = !had_mob_last_tick || last_mob_seen_at.elapsed() >= Duration::from_millis(1200);
            let base_cd = farm.skill_cooldown_secs.clamp(0.25, 120.0).min(2.0);
            let effective_cd = if fresh_pack {
                base_cd.min(0.6)
            } else {
                base_cd
            };
            if last_skill_at.elapsed() >= Duration::from_secs_f64(effective_cd)
                && is_holding_sword(bot)
            {
                let torso = Vec3::new(
                    skill_target.pos.x,
                    skill_target.pos.y + 0.95,
                    skill_target.pos.z,
                );
                right_click_held_item_at(bot, Some(torso));
                *last_skill_at = Instant::now();
            }
        }

        if !in_range.is_empty() {
            if chasing {
                safe_force_stop_pathfinding(bot);
                bot.walk(WalkDirection::None);
                disable_sprint(bot);
                chasing = false;
                last_chase_target = None;
            }
            had_mob_last_tick = true;
            last_mob_seen_at = Instant::now();

            if farm.priority == "lowest_hp" {
                in_range.sort_by(|a, b| {
                    a.hp.partial_cmp(&b.hp)
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| a.dist.partial_cmp(&b.dist).unwrap_or(std::cmp::Ordering::Equal))
                });
            } else {
                in_range.sort_by(|a, b| a.dist.partial_cmp(&b.dist).unwrap_or(std::cmp::Ordering::Equal));
            }

            // Ultra-fast PvE Kill Aura: slash EVERY SINGLE mob in attack range (no 3-mob cap, no slow vanilla cooldown)!
            let dungeon_aps = farm.attacks_per_sec.max(12.0).clamp(12.0, 20.0);
            let min_interval = Duration::from_secs_f64(1.0 / dungeon_aps);
            if last_attack_at.elapsed() >= min_interval {
                for target in in_range {
                    if farm.look_at_target {
                        bot.look_at(Vec3::new(target.pos.x, target.pos.y + 0.9, target.pos.z));
                    }
                    bot.attack(target.entity);
                }
                *last_attack_at = Instant::now();
            }
            let pace_ms = ((1000.0 / dungeon_aps) * 0.55).clamp(40.0, 65.0) as u64;
            loop_delay = Duration::from_millis(pace_ms);
        } else if !out_of_range.is_empty() {
            had_mob_last_tick = true;
            last_mob_seen_at = Instant::now();
            out_of_range.sort_by(|a, b| {
                a.dist
                    .partial_cmp(&b.dist)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            let target = &out_of_range[0];
            let target_shifted =
                last_chase_target.is_none_or(|prev| prev.distance_to(target.pos) > 2.2);
            let need_repath = !chasing
                || bot.is_goto_target_reached()
                || (target_shifted && last_chase_at.elapsed() >= Duration::from_millis(900))
                || last_chase_at.elapsed() >= Duration::from_millis(2200);
            if need_repath {
                last_chase_at = Instant::now();
                last_chase_target = Some(target.pos);
                chasing = true;
                let stop_radius = (attack_range - 0.85).max(1.5) as f32;
                bot.start_goto_with_opts(
                    RadiusGoal::new(target.pos, stop_radius),
                    PathfinderOpts::new()
                        .allow_mining(false)
                        .retry_on_no_path(false)
                        .min_timeout(PathfinderTimeout::Time(Duration::from_millis(350)))
                        .max_timeout(PathfinderTimeout::Time(Duration::from_secs(2)))
                        .successors_fn(dungeon_noel_move),
                );
            }
            loop_delay = Duration::from_millis(75);
        } else {
            had_mob_last_tick = false;
            if chasing {
                stop_pathfinding_clean(bot).await;
                chasing = false;
                last_chase_target = None;
            }
            let cur = bot.position();
            if cur.distance_to(anchor_vec) > 2.4
                && last_mob_seen_at.elapsed() >= Duration::from_millis(700)
            {
                let label = format!("điểm gốc Ải {current_stage} Dungeon Noel");
                let _ = navigate_dungeon_stage(
                    bot,
                    manager,
                    runner,
                    session_id,
                    current_stage,
                    anchor,
                    1.6,
                    &label,
                    allow_high_drop,
                    is_boss_stage,
                    last_skill_at,
                    last_attack_at,
                )
                .await;
                loop_delay = Duration::from_millis(80);
            } else {
                loop_delay = Duration::from_millis(120);
            }
        }
    }
}

enum OpenDungeonMenuStatus {
    Opened,
    AlreadyInDungeon,
    Timeout,
    Cancelled,
}

async fn open_dungeon_menu_fresh(
    bot: &Client,
    manager: &Arc<BotManager>,
    runner: &Arc<AccountRunner>,
    session_id: u64,
    acc_id: &str,
    username: &str,
) -> OpenDungeonMenuStatus {
    if is_currently_in_noel_dungeon(bot, runner) {
        return OpenDungeonMenuStatus::AlreadyInDungeon;
    }
    let h_old = bot.get_inventory();
    if h_old.id() != 0 {
        h_old.close();
        sleep(Duration::from_millis(240)).await;
    }
    if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
        return OpenDungeonMenuStatus::Cancelled;
    }

    let prev_waiting_warp = {
        let mut rt = runner.inner.lock();
        let prev = rt.waiting_for_warp_menu;
        rt.waiting_for_warp_menu = false;
        prev
    };
    bot.ecs
        .lock()
        .entity_mut(bot.entity)
        .insert(WaitingForInventoryOpen);
    bot.chat("/dungeon".to_string());
    manager.log_acc(
        acc_id,
        username,
        "system",
        "🏰 Đã gửi /dungeon tại Map 1 — chờ bảng 9×4 mở ra...",
    );

    let open_deadline = Instant::now() + Duration::from_secs(6);
    let mut gui_opened = false;
    while Instant::now() < open_deadline {
        sleep(Duration::from_millis(120)).await;
        if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
            runner.inner.lock().waiting_for_warp_menu = prev_waiting_warp;
            return OpenDungeonMenuStatus::Cancelled;
        }
        if is_currently_in_noel_dungeon(bot, runner) {
            runner.inner.lock().waiting_for_warp_menu = prev_waiting_warp;
            return OpenDungeonMenuStatus::AlreadyInDungeon;
        }
        let still_waiting = bot
            .ecs
            .lock()
            .get::<WaitingForInventoryOpen>(bot.entity)
            .is_some();
        let ready = bot.get_component::<Inventory>().is_some_and(|inv| {
            if inv.id == 0 {
                return false;
            }
            let Some(cmenu) = &inv.container_menu else {
                return false;
            };
            let all_slots = cmenu.slots();
            let player_start = all_slots.len().saturating_sub(36);
            player_start >= 9 && all_slots.iter().take(player_start).any(|s| !s.is_empty())
        });
        if !still_waiting && ready {
            gui_opened = true;
            break;
        }
    }
    runner.inner.lock().waiting_for_warp_menu = prev_waiting_warp;

    if !gui_opened {
        let has_container = bot
            .get_component::<Inventory>()
            .is_some_and(|inv| inv.id != 0 && inv.container_menu.is_some());
        if !has_container {
            return OpenDungeonMenuStatus::Timeout;
        }
    }

    sleep(Duration::from_millis(280)).await;
    OpenDungeonMenuStatus::Opened
}

#[allow(clippy::too_many_arguments)]
async fn replay_dungeon_difficulty_clicks(
    bot: &Client,
    manager: &Arc<BotManager>,
    runner: &Arc<AccountRunner>,
    session_id: u64,
    acc_id: &str,
    username: &str,
    difficulty_clicks: &[DungeonClickStep],
    confirm_slot: usize,
) -> bool {
    for (step_idx, step) in difficulty_clicks.iter().enumerate() {
        if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
            return false;
        }
        if is_currently_in_noel_dungeon(bot, runner) {
            return true;
        }
        let is_last_step = step_idx + 1 == difficulty_clicks.len();

        let (click_slot, before_inv_id, before_fp, skip_as_enter, item_label) = {
            let mut chosen = step.slot;
            let mut cid = 0i32;
            let mut fp = Vec::new();
            let mut is_enter = false;
            let mut label = if step.name.trim().is_empty() {
                format!("Ô #{}", step.slot + 1)
            } else {
                step.name.trim().to_string()
            };
            if let Some(inv) = bot.get_component::<Inventory>() {
                cid = inv.id;
                if let Some(cmenu) = &inv.container_menu {
                    let all = cmenu.slots();
                    let p_start = all.len().saturating_sub(36);
                    let at_req = all.get(step.slot).filter(|s| !is_glass_pane_stack(s));
                    if at_req.is_none() && !step.name.trim().is_empty() {
                        let needle =
                            normalize_mc_font(&strip_mc_colors(&step.name)).to_lowercase();
                        for (i, s) in all.iter().take(p_start).enumerate() {
                            if is_glass_pane_stack(s) {
                                continue;
                            }
                            let joined = collect_stack_text_lines(s).join(" ").to_lowercase();
                            if normalize_mc_font(&joined).contains(&needle) {
                                chosen = i;
                                break;
                            }
                        }
                    }
                    if let Some(s) = all.get(chosen) {
                        label = describe_stack_short(s);
                        if is_last_step && (item_matches_dungeon_enter(s) || chosen == confirm_slot)
                        {
                            is_enter = true;
                        }
                    }
                    for s in all.iter().take(p_start) {
                        fp.push(format!(
                            "{}:{}|{}",
                            kind_path(s.kind()),
                            s.count(),
                            collect_stack_text_lines(s).join("\n")
                        ));
                    }
                }
            }
            (chosen, cid, fp, is_enter, label)
        };

        if skip_as_enter {
            continue;
        }

        let handle = bot.get_inventory();
        if handle.id() == 0 {
            break;
        }
        if step.right_click {
            handle.right_click(click_slot);
        } else {
            handle.left_click(click_slot);
        }
        manager.log_acc(
            acc_id,
            username,
            "system",
            format!(
                "🏰 Đã bấm chọn độ khó ở ô #{} [{}] — chờ bảng cập nhật...",
                click_slot + 1,
                item_label
            ),
        );

        let wait_upd = Instant::now() + Duration::from_millis(1500);
        while Instant::now() < wait_upd {
            sleep(Duration::from_millis(120)).await;
            if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
                return false;
            }
            if is_currently_in_noel_dungeon(bot, runner) {
                return true;
            }
            let updated = bot.get_component::<Inventory>().is_some_and(|inv| {
                if inv.id != 0 && inv.id != before_inv_id {
                    return true;
                }
                if let Some(cmenu) = &inv.container_menu {
                    let all = cmenu.slots();
                    let p_start = all.len().saturating_sub(36);
                    let cur_fp: Vec<String> = all
                        .iter()
                        .take(p_start)
                        .map(|s| {
                            format!(
                                "{}:{}|{}",
                                kind_path(s.kind()),
                                s.count(),
                                collect_stack_text_lines(s).join("\n")
                            )
                        })
                        .collect();
                    return cur_fp != before_fp;
                }
                false
            });
            if updated {
                sleep(Duration::from_millis(240)).await;
                break;
            }
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
async fn run_noel_dungeon_flow(
    bot: Client,
    manager: Arc<BotManager>,
    runner: Arc<AccountRunner>,
    session_id: u64,
    was_server_ac: bool,
    difficulty_clicks: Vec<DungeonClickStep>,
    live_prepared: bool,
    confirm_slot: usize,
) {
    let Some(acc) = manager.get_account(&runner.account_id) else {
        return;
    };
    let acc_id = acc.id.clone();
    let username = acc.username.clone();

    stop_pathfinding_clean(&bot).await;
    if was_server_ac && runner.is_session_valid(&bot, session_id) {
        stop_autoclick_for_nuker_return(&bot, &manager, &runner, session_id, Some(true)).await;
    }

    let cleanup = |mgr: &Arc<BotManager>, rnr: &Arc<AccountRunner>, sid: u64, client: &Client| {
        if rnr.is_session_valid(client, sid) {
            client.set_anti_knockback(mgr.get_settings().anti_knockback_enabled, 0.0, 0.0);
        }
        let mut rt = rnr.inner.lock();
        if rt.session_id == sid {
            rt.active_task_handle = None;
            rt.dungeon_map = None;
            rt.dungeon_stage = None;
            rt.dungeon_stage_text = None;
            rt.dungeon_enemies_left = None;
            rt.dungeon_completed = false;
            if rt.phase == "dungeon" {
                rt.phase = "online".to_string();
            }
        }
        drop(rt);
        mgr.emit_state();
    };

    // STEP 1: Enter Noel Dungeon (skip completely if ALREADY inside Dungeon!)
    let mut just_entered_dungeon = false;
    if is_currently_in_noel_dungeon(&bot, &runner) {
        let h_any = bot.get_inventory();
        if h_any.id() != 0 {
            h_any.close();
        }
        let cp = bot.position();
        manager.log_acc(
            &acc_id,
            &username,
            "success",
            format!(
                "❄ Đã ở sẵn trong Dungeon Map Noel ({:.1}, {:.0}, {:.1}) — bỏ qua bước mở /dungeon và vượt ải ngay!",
                cp.x, cp.y, cp.z
            ),
        );
    } else {
        // Check if this account ALREADY has the live /dungeon menu open at Map 1 from the web modal
        let has_live_menu_ready = live_prepared
            && is_on_map1_spawn_platform(bot.position())
            && bot
                .get_component::<Inventory>()
                .is_some_and(|inv| inv.id != 0 && inv.container_menu.is_some());

        if has_live_menu_ready {
            manager.log_acc(
                &acc_id,
                &username,
                "system",
                "🏰 Đang mở sẵn bảng /dungeon từ bước chọn độ khó — bấm thẳng nút vào Dungeon!",
            );
        } else {
            if is_at_hub(bot.position()) {
                let entered_cluster =
                    ensure_in_boxmining_cluster(&bot, &manager, &runner, session_id, true).await;
                if !entered_cluster
                    || !runner.is_session_valid(&bot, session_id)
                    || runner.is_task_cancelled()
                {
                    cleanup(&manager, &runner, session_id, &bot);
                    return;
                }
            }

            if !is_on_map1_spawn_platform(bot.position()) {
                let at_map1 = return_to_sanh_via_spawn(
                    &bot,
                    &manager,
                    &runner,
                    session_id,
                    &acc_id,
                    &username,
                    "Dungeon Noel",
                )
                .await;
                if !at_map1
                    && runner.is_session_valid(&bot, session_id)
                    && !runner.is_task_cancelled()
                {
                    let _ = warp_to_map_slot_direct(
                        &bot,
                        &manager,
                        &runner,
                        session_id,
                        10,
                        "MAP 1",
                        &acc_id,
                        &username,
                    )
                    .await;
                }
            }
            if !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled() {
                cleanup(&manager, &runner, session_id, &bot);
                return;
            }

            match open_dungeon_menu_fresh(&bot, &manager, &runner, session_id, &acc_id, &username)
                .await
            {
                OpenDungeonMenuStatus::Opened => {}
                OpenDungeonMenuStatus::AlreadyInDungeon => {}
                OpenDungeonMenuStatus::Cancelled => {
                    cleanup(&manager, &runner, session_id, &bot);
                    return;
                }
                OpenDungeonMenuStatus::Timeout => {
                    manager.log_acc(
                        &acc_id,
                        &username,
                        "error",
                        "🏰 Không mở được bảng /dungeon sau 6 giây — đã dừng Dungeon.",
                    );
                    cleanup(&manager, &runner, session_id, &bot);
                    return;
                }
            }

            if !is_currently_in_noel_dungeon(&bot, &runner) && !difficulty_clicks.is_empty() {
                if !replay_dungeon_difficulty_clicks(
                    &bot,
                    &manager,
                    &runner,
                    session_id,
                    &acc_id,
                    &username,
                    &difficulty_clicks,
                    confirm_slot,
                )
                .await
                {
                    cleanup(&manager, &runner, session_id, &bot);
                    return;
                }
            }
        }

        let mut entered_dungeon = is_currently_in_noel_dungeon(&bot, &runner);
        let mut last_clicked_slot_1based = confirm_slot + 1;
        let mut last_clicked_label = String::new();
        let mut last_menu_summary = String::new();

        if !entered_dungeon {
            let pos_before_enter = bot.position();
            let prev_bb = runner.inner.lock().dungeon_bossbar_seen_at;

            for enter_try in 1..=2 {
                if !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled() {
                    cleanup(&manager, &runner, session_id, &bot);
                    return;
                }
                if is_currently_in_noel_dungeon(&bot, &runner) {
                    entered_dungeon = true;
                    break;
                }

                // If container closed between steps/attempts, wait briefly for delayed teleport, then re-open /dungeon
                let container_open = bot
                    .get_component::<Inventory>()
                    .is_some_and(|inv| inv.id != 0 && inv.container_menu.is_some());
                if !container_open {
                    let settle_deadline = Instant::now() + Duration::from_millis(1600);
                    while Instant::now() < settle_deadline {
                        sleep(Duration::from_millis(140)).await;
                        if !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled()
                        {
                            cleanup(&manager, &runner, session_id, &bot);
                            return;
                        }
                        let cp = bot.position();
                        if is_currently_in_noel_dungeon(&bot, &runner)
                            || (cp.distance_to(pos_before_enter) > 40.0
                                && !is_at_sanh(cp)
                                && !is_at_hub(cp))
                        {
                            entered_dungeon = true;
                            break;
                        }
                        if bot
                            .get_component::<Inventory>()
                            .is_some_and(|inv| inv.id != 0 && inv.container_menu.is_some())
                        {
                            sleep(Duration::from_millis(220)).await;
                            break;
                        }
                    }
                    if entered_dungeon {
                        break;
                    }
                    let still_closed = bot
                        .get_component::<Inventory>()
                        .is_none_or(|inv| inv.id == 0 || inv.container_menu.is_none());
                    if still_closed {
                        match open_dungeon_menu_fresh(
                            &bot, &manager, &runner, session_id, &acc_id, &username,
                        )
                        .await
                        {
                            OpenDungeonMenuStatus::Opened => {
                                if !difficulty_clicks.is_empty() {
                                    let _ = replay_dungeon_difficulty_clicks(
                                        &bot,
                                        &manager,
                                        &runner,
                                        session_id,
                                        &acc_id,
                                        &username,
                                        &difficulty_clicks,
                                        confirm_slot,
                                    )
                                    .await;
                                }
                            }
                            OpenDungeonMenuStatus::AlreadyInDungeon => {
                                entered_dungeon = true;
                                break;
                            }
                            OpenDungeonMenuStatus::Cancelled => {
                                cleanup(&manager, &runner, session_id, &bot);
                                return;
                            }
                            OpenDungeonMenuStatus::Timeout => continue,
                        }
                    }
                }

                let (actual_enter_slot, enter_item_label, menu_summary) = bot
                    .get_component::<Inventory>()
                    .and_then(|inv| inv.container_menu.as_ref().map(|m| m.slots().to_vec()))
                    .map(|all| {
                        let (slot_idx, label) = find_dungeon_enter_slot(&all, confirm_slot);
                        let summary = summarize_dungeon_container_slots(&all);
                        (slot_idx, label, summary)
                    })
                    .unwrap_or_else(|| {
                        (
                            confirm_slot,
                            format!("Ô #{}", confirm_slot + 1),
                            "không đọc được bảng".to_string(),
                        )
                    });

                last_clicked_slot_1based = actual_enter_slot + 1;
                last_clicked_label = enter_item_label.clone();
                last_menu_summary = menu_summary;

                let h_enter = bot.get_inventory();
                if h_enter.id() != 0 {
                    h_enter.left_click(actual_enter_slot);
                    manager.log_acc(
                        &acc_id,
                        &username,
                        "system",
                        format!(
                            "🏰 Đã bấm ô #{} [{}] để vào Dungeon Map Noel (lần {enter_try}/2)...",
                            actual_enter_slot + 1,
                            enter_item_label
                        ),
                    );
                }

                let tp_deadline = Instant::now() + Duration::from_millis(5500);
                while Instant::now() < tp_deadline {
                    sleep(Duration::from_millis(140)).await;
                    if !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled() {
                        cleanup(&manager, &runner, session_id, &bot);
                        return;
                    }
                    let cp = bot.position();
                    let got_new_bb = runner
                        .inner
                        .lock()
                        .dungeon_bossbar_seen_at
                        .is_some_and(|t| Some(t) != prev_bb);
                    if is_in_dungeon_dimension(&bot)
                        || is_in_noel_dungeon_area(cp)
                        || got_new_bb
                        || (cp.distance_to(pos_before_enter) > 40.0
                            && !is_at_sanh(cp)
                            && !is_at_hub(cp))
                    {
                        entered_dungeon = true;
                        break;
                    }
                }
                if entered_dungeon {
                    break;
                }
            }
        }

        if entered_dungeon {
            // Wait briefly for post-teleport landing position & chunks to stabilize
            sleep(Duration::from_millis(500)).await;
        }

        let arrived_ok = entered_dungeon || is_currently_in_noel_dungeon(&bot, &runner);
        if !arrived_ok {
            let h_c = bot.get_inventory();
            if h_c.id() != 0 {
                h_c.close();
            }
            let cp = bot.position();
            manager.log_acc(
                &acc_id,
                &username,
                "error",
                format!(
                    "🏰 Chưa dịch chuyển được vào Dungeon Map Noel sau khi bấm ô #{last_clicked_slot_1based} [{last_clicked_label}] (vị trí hiện tại {:.1}, {:.0}, {:.1} | bảng /dungeon: {last_menu_summary}) — hãy kiểm tra vé/điều kiện vào Dungeon.",
                    cp.x, cp.y, cp.z
                ),
            );
            cleanup(&manager, &runner, session_id, &bot);
            return;
        }

        just_entered_dungeon = true;

        let chunk_wait = Instant::now() + Duration::from_millis(1600);
        while Instant::now() < chunk_wait {
            let cp = bot.position();
            let cbp = BlockPos::new(
                cp.x.floor() as i32,
                cp.y.floor() as i32,
                cp.z.floor() as i32,
            );
            if is_chunk_loaded_at(&bot, cbp) {
                sleep(Duration::from_millis(250)).await;
                break;
            }
            sleep(Duration::from_millis(100)).await;
        }

        // Fresh dungeon entry always begins strictly at Stage 1
        {
            let mut rt = runner.inner.lock();
            rt.dungeon_stage = Some(1);
            rt.dungeon_completed = false;
        }

        let cp = bot.position();
        manager.log_acc(
            &acc_id,
            &username,
            "success",
            format!(
                "❄ Đã vào Dungeon Map Noel ({:.1}, {:.0}, {:.1})! Bắt đầu vượt 10 ải theo thứ tự 1 → 10...",
                cp.x, cp.y, cp.z
            ),
        );
    }

    // Calibrate per-instance (ΔX, ΔZ) offset inside `minecraft:dungeon_world`
    // Wait briefly if teleport position hasn't landed in Dungeon coordinates (Z > 9000) yet!
    if just_entered_dungeon && bot.position().z < 9000.0 {
        let pos_wait = Instant::now() + Duration::from_millis(2500);
        while Instant::now() < pos_wait {
            if !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled() {
                cleanup(&manager, &runner, session_id, &bot);
                return;
            }
            if bot.position().z > 9000.0 {
                break;
            }
            sleep(Duration::from_millis(100)).await;
        }
    }
    let entry_pos = bot.position();
    let (inst_dx, inst_dz) = compute_noel_instance_offset(entry_pos, just_entered_dungeon);
    let stage1_shifted = shift_noel_coord(NOEL_STAGE_ANCHORS[0].1, inst_dx, inst_dz);
    manager.log_acc(
        &acc_id,
        &username,
        "system",
        format!(
            "❄ Hiệu chỉnh tọa độ instance Dungeon Noel: vị trí ({:.1}, {:.0}, {:.1}) • offset (ΔX {:+.0}, ΔZ {:+.0}) → Ải 1 = ({:.1}, {:.0}, {:.1})",
            entry_pos.x,
            entry_pos.y,
            entry_pos.z,
            inst_dx,
            inst_dz,
            stage1_shifted.x,
            stage1_shifted.y,
            stage1_shifted.z
        ),
    );

    // Keep view_distance = 10 (160m) & anti-knockback active across the ENTIRE Dungeon run
    // AND equip strongest sword immediately before Stage 1!
    apply_bot_power_profile(&bot, &runner, 30, 20, 10);
    bot.set_anti_knockback(true, 0.0, 0.0);
    if manager.get_settings().farm.auto_equip_weapon
        && let Some(wname) = equip_strongest_weapon(&bot).await
    {
        runner.inner.lock().farm_weapon = Some(wname.clone());
        manager.log_acc(
            &acc_id,
            &username,
            "system",
            format!("❄ Dungeon: đã trang bị sẵn vũ khí mạnh nhất [{wname}]."),
        );
    }

    let mut dungeon_last_skill_at = Instant::now() - Duration::from_secs(300);
    let mut dungeon_last_attack_at = Instant::now() - Duration::from_secs(300);

    // STEP 2: Strict sequential Stages 1 -> 2 -> ... -> 9 (Stage 5 & 6 share the exact same anchor!)
    let mut stage: u8 = if just_entered_dungeon {
        1
    } else {
        runner.inner.lock().dungeon_stage.unwrap_or(1).clamp(1, 10)
    };
    let mut last_stage_anchor: Option<Coord> = None;

    while stage <= 9 {
        if !runner.is_session_valid(&bot, session_id)
            || runner.is_task_cancelled()
            || !is_currently_in_noel_dungeon(&bot, &runner)
        {
            break;
        }

        let Some(&(_, base_anchor, allow_high_drop)) =
            NOEL_STAGE_ANCHORS.iter().find(|(s, _, _)| *s == stage)
        else {
            break;
        };
        let anchor = shift_noel_coord(base_anchor, inst_dx, inst_dz);

        {
            let mut rt = runner.inner.lock();
            rt.dungeon_stage = Some(stage);
            if rt.dungeon_stage_text.is_none() {
                rt.dungeon_stage_text = Some(format!("❄ Ải {stage}/10"));
            }
        }
        manager.emit_state();

        let same_as_prev = last_stage_anchor == Some(anchor);
        if same_as_prev {
            manager.log_acc(
                &acc_id,
                &username,
                "system",
                format!(
                    "❄ Ải {stage}/10 dùng chung tọa độ ({:.2}, {:.0}, {:.2}) — tiếp tục quét & đánh quái tại chỗ!",
                    anchor.x, anchor.y, anchor.z
                ),
            );
        } else {
            manager.log_acc(
                &acc_id,
                &username,
                "system",
                format!(
                    "❄ Di chuyển thẳng tới Ải {stage}/10 ({:.2}, {:.0}, {:.2}){}...",
                    anchor.x,
                    anchor.y,
                    anchor.z,
                    if allow_high_drop {
                        " • cho phép nhảy xuống bỏ qua velocity"
                    } else {
                        ""
                    }
                ),
            );
            let label = format!("Ải {stage} Dungeon Noel");
            let reached = navigate_dungeon_stage(
                &bot,
                &manager,
                &runner,
                session_id,
                stage,
                anchor,
                1.4,
                &label,
                allow_high_drop,
                false,
                &mut dungeon_last_skill_at,
                &mut dungeon_last_attack_at,
            )
            .await;
            if !reached {
                break;
            }
        }
        last_stage_anchor = Some(anchor);

        if !runner.is_session_valid(&bot, session_id)
            || runner.is_task_cancelled()
            || !is_currently_in_noel_dungeon(&bot, &runner)
        {
            break;
        }

        let advanced = run_dungeon_stage_combat(
            &bot,
            &manager,
            &runner,
            session_id,
            &acc_id,
            &username,
            stage,
            anchor,
            false,
            allow_high_drop,
            &mut dungeon_last_skill_at,
            &mut dungeon_last_attack_at,
        )
        .await;
        if !advanced {
            break;
        }

        let hud_completed = runner.inner.lock().dungeon_completed;
        if hud_completed {
            break;
        }
        // Strictly advance one stage at a time: 1 -> 2 -> 3 -> ... -> 10
        let next_stage = (stage + 1).min(10);
        manager.log_acc(
            &acc_id,
            &username,
            "success",
            format!("❄ Đã hoàn tất Ải {stage}/10 — chuyển sang Ải {next_stage}/10!"),
        );
        stage = next_stage;
    }

    // STEP 3: Stage 10 — Parkour (7 jumps) -> Boss (shifted by inst_dx, inst_dz!)
    let boss_coord = shift_noel_coord(NOEL_BOSS_COORD, inst_dx, inst_dz);
    let parkour_jumps: Vec<(Coord, Coord)> = NOEL_PARKOUR_JUMPS
        .iter()
        .map(|&(tk, ld)| {
            (
                shift_noel_coord(tk, inst_dx, inst_dz),
                shift_noel_coord(ld, inst_dx, inst_dz),
            )
        })
        .collect();

    if stage == 10
        && runner.is_session_valid(&bot, session_id)
        && !runner.is_task_cancelled()
        && is_currently_in_noel_dungeon(&bot, &runner)
        && !runner.inner.lock().dungeon_completed
    {
        {
            let mut rt = runner.inner.lock();
            rt.dungeon_stage = Some(10);
            if rt.dungeon_stage_text.is_none() {
                rt.dungeon_stage_text = Some("❄ Ải 10/10 • Parkour & Boss".to_string());
            }
        }
        manager.emit_state();

        let boss_vec = boss_coord.to_vec3();
        if bot.position().distance_to(boss_vec) > 18.0 {
            manager.log_acc(
                &acc_id,
                &username,
                "system",
                "❄ Ải 10/10: bắt đầu vượt 7 bước Parkour để tới khu Boss...",
            );
            bot.set_anti_knockback(true, 0.0, 0.0);

            let mut jump_idx: usize = 0;
            let mut total_attempts: u32 = 0;
            while jump_idx < parkour_jumps.len() && total_attempts < 28 {
                if !runner.is_session_valid(&bot, session_id)
                    || runner.is_task_cancelled()
                    || !is_currently_in_noel_dungeon(&bot, &runner)
                    || runner.inner.lock().dungeon_completed
                {
                    break;
                }
                if !wait_dungeon_checkpoint_respawn(&bot, &runner, session_id).await {
                    break;
                }
                if bot.position().distance_to(boss_vec) <= 18.0 {
                    break;
                }

                let p_now = bot.position();
                let (_, land_coord) = parkour_jumps[jump_idx];
                if p_now.z < land_coord.z - 0.8 && p_now.y >= land_coord.y - 0.8 {
                    jump_idx += 1;
                    continue;
                }

                total_attempts += 1;
                let (takeoff, landing) = parkour_jumps[jump_idx];
                manager.log_acc(
                    &acc_id,
                    &username,
                    "system",
                    format!(
                        "🏃 Parkour {}/{}: lấy đà ({:.2}, {:.0}, {:.2}) → nhảy sang ({:.2}, {:.0}, {:.2})...",
                        jump_idx + 1,
                        parkour_jumps.len(),
                        takeoff.x,
                        takeoff.y,
                        takeoff.z,
                        landing.x,
                        landing.y,
                        landing.z
                    ),
                );

                let ok = execute_parkour_sprint_jump(
                    &bot,
                    &manager,
                    &runner,
                    session_id,
                    takeoff,
                    landing,
                    jump_idx + 1,
                )
                .await;

                if ok {
                    jump_idx += 1;
                } else {
                    sleep(Duration::from_millis(550)).await;
                    if !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled() {
                        break;
                    }
                    let cp = bot.position();
                    let mut best_j = 0usize;
                    let mut best_d = f64::MAX;
                    for (j, (tk, _)) in parkour_jumps.iter().enumerate() {
                        let d = cp.distance_to(tk.to_vec3());
                        if d < best_d {
                            best_d = d;
                            best_j = j;
                        }
                    }
                    manager.log_acc(
                        &acc_id,
                        &username,
                        "warn",
                        format!(
                            "🏃 Parkour bước #{} bị hụt — tự động thử lại từ bước #{}...",
                            jump_idx + 1,
                            best_j + 1
                        ),
                    );
                    jump_idx = best_j;
                }
            }
        }

        if runner.is_session_valid(&bot, session_id)
            && !runner.is_task_cancelled()
            && is_currently_in_noel_dungeon(&bot, &runner)
            && !runner.inner.lock().dungeon_completed
        {
            manager.log_acc(
                &acc_id,
                &username,
                "system",
                format!(
                    "👹 Đã vượt Parkour — di chuyển tới Boss Ải 10 ({:.3}, {:.0}, {:.3})!",
                    boss_coord.x, boss_coord.y, boss_coord.z
                ),
            );
            let _ = navigate_dungeon_stage(
                &bot,
                &manager,
                &runner,
                session_id,
                10,
                boss_coord,
                2.0,
                "Boss Ải 10 Dungeon Noel",
                false,
                true,
                &mut dungeon_last_skill_at,
                &mut dungeon_last_attack_at,
            )
            .await;

            if runner.is_session_valid(&bot, session_id)
                && !runner.is_task_cancelled()
                && is_currently_in_noel_dungeon(&bot, &runner)
            {
                manager.log_acc(
                    &acc_id,
                    &username,
                    "success",
                    "👹 Đã tới khu Boss Ải 10 — bắt đầu đánh Boss Dungeon Noel!",
                );
                let _ = run_dungeon_stage_combat(
                    &bot,
                    &manager,
                    &runner,
                    session_id,
                    &acc_id,
                    &username,
                    10,
                    boss_coord,
                    true,
                    false,
                    &mut dungeon_last_skill_at,
                    &mut dungeon_last_attack_at,
                )
                .await;
            }
        }
    }

    if runner.is_session_valid(&bot, session_id) && !runner.is_task_cancelled() {
        manager.log_acc(
            &acc_id,
            &username,
            "success",
            "🏆 Đã kết thúc lượt chạy Dungeon Map Noel!",
        );
    }

    stop_pathfinding_clean(&bot).await;
    cleanup(&manager, &runner, session_id, &bot);
}

// ============================================================================
// TASKS ENGINE: GUILD MISSIONS, ENCHANT & REFORGE
// ============================================================================

fn classify_guild_mission(
    slot_0based: usize,
    category: &str,
    stack: &ItemStack,
) -> Option<GuildMissionDto> {
    if stack.is_empty() {
        return None;
    }
    let item_id = kind_path(stack.kind());
    let title = stack
        .get_component::<CustomName>()
        .map(|c| strip_mc_colors(&c.name.to_string()))
        .or_else(|| {
            stack
                .get_component::<ItemName>()
                .map(|c| strip_mc_colors(&c.name.to_string()))
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| item_id.replace('_', " "));
    let lore: Vec<String> = stack
        .get_component::<Lore>()
        .map(|l| {
            l.lines
                .iter()
                .map(|line| strip_mc_colors(&line.to_string()))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let combined = format!("{} {}", title, lore.join(" ")).to_lowercase();

    let task_kind = if combined.contains("enchant")
        || combined.contains("phù phép")
        || combined.contains("phu phep")
    {
        "enchant"
    } else if combined.contains("reforge")
        || combined.contains("rèn lại")
        || combined.contains("ren lai")
    {
        "reforge"
    } else if combined.contains("kill")
        || combined.contains("slay")
        || combined.contains("giết")
        || combined.contains("giet")
        || combined.contains("diệt")
        || combined.contains("diet")
        || combined.contains("tiêu diệt")
        || combined.contains("tieu diet")
        || combined.contains("đánh quái")
        || combined.contains("danh quai")
        || combined.contains("hạ gục")
        || combined.contains("ha guc")
        || combined.contains("săn quái")
        || combined.contains("san quai")
        || combined.contains("mob")
        || combined.contains("monster")
        || combined.contains("quái")
        || combined.contains("quai")
        || combined.contains("boss")
    {
        "kill_mob"
    } else if combined.contains("mine")
        || combined.contains("break")
        || combined.contains("đào")
        || combined.contains("dao")
        || combined.contains("block")
        || combined.contains("ore")
        || combined.contains("quặng")
    {
        "mine"
    } else if combined.contains("online")
        || combined.contains("playtime")
        || combined.contains("thời gian")
        || combined.contains("afk")
        || combined.contains("phút")
        || combined.contains("giờ")
    {
        "online"
    } else {
        "other"
    };

    let (progress_current, progress_target) = parse_guild_quest_progress(&title, &lore);

    let completed = combined.contains("completed")
        || combined.contains("hoàn thành")
        || combined.contains("hoan thanh")
        || combined.contains("đã xong")
        || combined.contains("da xong")
        || combined.contains("claimed")
        || combined.contains("đã nhận")
        || combined.contains("100%")
        || combined.contains("✔")
        || combined.contains("✓")
        || (progress_target > 0 && progress_current >= progress_target);

    Some(GuildMissionDto {
        slot_1based: slot_0based + 1,
        slot_0based,
        category: category.to_string(),
        title,
        item_id,
        lore,
        task_kind: task_kind.to_string(),
        progress_current,
        progress_target,
        completed,
    })
}

fn parse_guild_gui(
    acc_id: &str,
    username: &str,
    title: String,
    contents: &[ItemStack],
    reroll_cooldown_secs: u64,
) -> GuildScanDto {
    let slots: Vec<Option<InventoryItemDto>> = contents
        .iter()
        .enumerate()
        .map(|(i, s)| item_stack_to_dto(i, s))
        .collect();

    // Image (1) 9x3 (0-based): slot 8 = 1-based slot 9 (shared), slots 12..=14 = 1-based 13..=15 (personal), slot 22 = 1-based 23 (server)
    let shared = contents
        .get(8)
        .and_then(|s| classify_guild_mission(8, "shared", s));
    let mut personal = Vec::new();
    for slot in 12..=14 {
        if let Some(s) = contents.get(slot)
            && let Some(m) = classify_guild_mission(slot, "personal", s)
        {
            personal.push(m);
        }
    }
    let server = contents
        .get(22)
        .and_then(|s| classify_guild_mission(22, "server", s));

    GuildScanDto {
        account_id: acc_id.to_string(),
        username: username.to_string(),
        scanned_at: Local::now().format("%H:%M:%S").to_string(),
        title,
        slots,
        shared,
        personal,
        server,
        reroll_cooldown_secs,
    }
}

async fn interact_nearest_npc_in_direction(
    bot: &Client,
    yaw_deg: f32,
) -> Option<azalea::container::ContainerHandle> {
    let bot_pos = bot.position();
    let yaw_rad = (yaw_deg as f64).to_radians();
    let look_x = -yaw_rad.sin();
    let look_z = yaw_rad.cos();

    let all_ents = safe_nearest_entities::<()>(bot);
    let mut best: Option<(NearbyEntity, f64)> = None;

    for ent in all_ents {
        if ent.entity == bot.entity {
            continue;
        }
        let k = ent.kind.as_str();
        if matches!(
            k,
            "item"
                | "experience_orb"
                | "arrow"
                | "spectral_arrow"
                | "text_display"
                | "item_display"
                | "block_display"
                | "painting"
                | "item_frame"
                | "glow_item_frame"
                | "area_effect_cloud"
        ) {
            continue;
        }
        if ent.dist > 6.5 {
            continue;
        }
        let dx = ent.pos.x - bot_pos.x;
        let dz = ent.pos.z - bot_pos.z;
        let horiz = (dx * dx + dz * dz).sqrt().max(0.001);
        let dot = (dx * look_x + dz * look_z) / horiz;
        // Prefer NPCs in the target direction (dot > 0.25) and close to bot
        let score = dot * 4.0 - ent.dist * 0.5;
        if best.as_ref().is_none_or(|(_, s)| score > *s) {
            best = Some((ent, score));
        }
    }

    let (npc, _) = best?;
    bot.look_at(npc.pos);
    sleep(Duration::from_millis(200)).await;

    let h = bot.get_inventory();
    if h.id() != 0 {
        h.close();
        sleep(Duration::from_millis(250)).await;
    }

    bot.ecs
        .lock()
        .entity_mut(bot.entity)
        .insert(WaitingForInventoryOpen);
    bot.entity_interact(npc.entity);
    bot.wait_for_container_open(Some(80)).await
}

fn safe_force_stop_pathfinding(bot: &Client) {
    let has_pf = {
        let ecs = bot.ecs.lock();
        ecs.get::<azalea::pathfinder::Pathfinder>(bot.entity)
            .is_some()
    };
    if has_pf {
        bot.force_stop_pathfinding();
        bot.walk(WalkDirection::None);
        disable_sprint(bot);
    }
}

async fn stop_pathfinding_clean(bot: &Client) {
    safe_force_stop_pathfinding(bot);
    // Wait for Azalea's ECS Update schedule to drain any StopPathfindingEvent
    // before a subsequent GotoEvent is sent (in PathfinderPlugin::build,
    // goto_listener runs before handle_stop_pathfinding_event in the same tick).
    sleep(Duration::from_millis(160)).await;
}

/// LuckyVN main Hub island (around 2971, 143, 2710 — completely outside all BoxMining maps).
fn is_at_hub(pos: Vec3) -> bool {
    pos.x >= 2800.0
        && pos.x <= 3200.0
        && pos.z >= 2500.0
        && pos.z <= 2950.0
        && pos.y >= 90.0
        && pos.y <= 220.0
}

fn is_at_sanh(pos: Vec3) -> bool {
    let horiz = ((pos.x - SANH_SPAWN_COORD.x).powi(2) + (pos.z - SANH_SPAWN_COORD.z).powi(2)).sqrt();
    let dy = (pos.y - SANH_SPAWN_COORD.y).abs();
    horiz <= 6.0 && dy <= 4.0
}

/// Wider Map 1 / Sảnh spawn platform detector (covers spawn + AFK portal corridor around Y=200)
/// so bots that failed to warp off Map 1 NEVER wander off trying to walk thousands of blocks!
fn is_on_map1_spawn_platform(pos: Vec3) -> bool {
    let horiz = ((pos.x - SANH_SPAWN_COORD.x).powi(2) + (pos.z - SANH_SPAWN_COORD.z).powi(2)).sqrt();
    let dy = (pos.y - SANH_SPAWN_COORD.y).abs();
    horiz <= 28.0 && dy <= 8.0
}

async fn return_to_sanh_via_spawn(
    bot: &Client,
    manager: &Arc<BotManager>,
    runner: &Arc<AccountRunner>,
    session_id: u64,
    acc_id: &str,
    username: &str,
    reason: &str,
) -> bool {
    stop_pathfinding_clean(bot).await;
    let h = bot.get_inventory();
    if h.id() != 0 {
        h.close();
        sleep(Duration::from_millis(250)).await;
    }

    if is_at_sanh(bot.position()) {
        manager.log_acc(
            acc_id,
            username,
            "system",
            format!("{reason}: đã ở Sảnh (0.5, 201, 0.5) — thực hiện yêu cầu ngay."),
        );
        return true;
    }

    for attempt in 1..=2 {
        if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
            return false;
        }
        stop_pathfinding_clean(bot).await;
        bot.chat("/spawn");
        manager.log_acc(
            acc_id,
            username,
            "system",
            format!("{reason}: dừng hành động cũ và gửi /spawn về Sảnh (0.5, 201, 0.5) (lần {attempt}/2)..."),
        );

        let deadline = Instant::now() + Duration::from_secs(7);
        while Instant::now() < deadline {
            sleep(Duration::from_millis(250)).await;
            if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
                return false;
            }
            if is_at_sanh(bot.position()) {
                stop_pathfinding_clean(bot).await;
                sleep(Duration::from_millis(450)).await;
                let p = bot.position();
                manager.log_acc(
                    acc_id,
                    username,
                    "success",
                    format!(
                        "{reason}: đã về Sảnh ({:.2}, {:.1}, {:.2}) — bắt đầu thực hiện yêu cầu mới!",
                        p.x, p.y, p.z
                    ),
                );
                return true;
            }
        }
    }

    let p = bot.position();
    manager.log_acc(
        acc_id,
        username,
        "warn",
        format!(
            "{reason}: chưa thấy dịch chuyển về Sảnh (0.5, 201, 0.5) (hiện tại {:.1}, {:.1}, {:.1}).",
            p.x, p.y, p.z
        ),
    );
    false
}

async fn ensure_in_map1_area(
    bot: &Client,
    manager: &Arc<BotManager>,
    runner: &Arc<AccountRunner>,
    session_id: u64,
    target_pos: Coord,
) -> bool {
    let target_vec = target_pos.to_vec3();
    if bot.position().distance_to(target_vec) < 160.0 {
        return true;
    }

    let settings = manager.get_settings();
    bot.chat(settings.lobby_command.clone());
    sleep(Duration::from_secs(5)).await;
    if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
        return false;
    }

    if bot.position().distance_to(target_vec) < 160.0 {
        return true;
    }

    // Explicitly warp to Map 1 (0-based slot 10)
    let map1_slot = manager
        .store
        .lock()
        .maps
        .iter()
        .find(|m| m.id == "map1" || m.uid == "map1")
        .map(|m| m.warp_slot)
        .unwrap_or(10);

    let h = bot.get_inventory();
    if h.id() != 0 {
        h.close();
        sleep(Duration::from_millis(250)).await;
    }

    bot.ecs
        .lock()
        .entity_mut(bot.entity)
        .insert(WaitingForInventoryOpen);
    bot.chat(settings.warp_command.clone());
    if let Some(handle) = bot.wait_for_container_open(Some(80)).await {
        sleep(Duration::from_millis(350)).await;
        handle.left_click(map1_slot);
        sleep(Duration::from_secs(4)).await;
    }
    runner.is_session_valid(bot, session_id) && !runner.is_task_cancelled()
}

async fn pull_item_from_pv_if_needed(
    bot: &Client,
    runner: &Arc<AccountRunner>,
    session_id: u64,
    source: &str,
    slot: usize,
) -> Result<(String, Option<String>), String> {
    let src = source.trim().to_lowercase();
    if let Some(pv_str) = src.strip_prefix("pv")
        && let Ok(pv_num) = pv_str.parse::<u8>()
        && (1..=4).contains(&pv_num)
    {
        let h = bot.get_inventory();
        if h.id() != 0 {
            h.close();
            sleep(Duration::from_millis(300)).await;
        }
        bot.ecs
            .lock()
            .entity_mut(bot.entity)
            .insert(WaitingForInventoryOpen);
        bot.chat(format!("/pv {pv_num}"));
        let Some(handle) = bot
            .wait_for_container_open(Some(80))
            .await
        else {
            return Err(format!("Không mở được /pv {pv_num} để lấy vật phẩm."));
        };
        sleep(Duration::from_millis(350)).await;
        let contents = handle.contents().unwrap_or_default();
        let Some(stack) = contents.get(slot) else {
            handle.close();
            return Err(format!("Ô PV #{slot} không tồn tại."));
        };
        let Some(ident) = stack_item_identity(stack) else {
            handle.close();
            return Err(format!("Ô PV #{slot} đang trống."));
        };
        handle.shift_click(slot);
        let pull_deadline = Instant::now() + Duration::from_millis(1000);
        sleep(Duration::from_millis(220)).await;
        while Instant::now() < pull_deadline {
            let slot_empty = handle
                .contents()
                .and_then(|c| c.get(slot).cloned())
                .is_none_or(|s| s.is_empty());
            if slot_empty && is_cursor_carried_empty(bot) {
                break;
            }
            sleep(Duration::from_millis(40)).await;
        }
        if !is_cursor_carried_empty(bot) {
            safe_put_carried_back_to_empty_slot(bot, &handle, None).await;
        }
        handle.close();
        sleep(Duration::from_millis(350)).await;
        if !runner.is_session_valid(bot, session_id) {
            return Err("Bot đã ngắt kết nối.".to_string());
        }
        return Ok(ident);
    }

    // Item is already in player inventory or hotbar
    let inv = bot
        .get_component::<Inventory>()
        .ok_or_else(|| format!("Không đọc được kho đồ"))?;
    let player = inv.inventory_menu.as_player();
    let idx = if src == "hotbar" {
        if slot >= 36 && slot <= 44 {
            27 + (slot - 36)
        } else if slot < 9 {
            27 + slot
        } else {
            return Err("Ô Hotbar không hợp lệ.".to_string());
        }
    } else if slot >= 9 && slot <= 35 {
        slot - 9
    } else if slot < 27 {
        slot
    } else {
        return Err("Ô Kho đồ không hợp lệ.".to_string());
    };
    let Some(stack) = player.inventory.get(idx) else {
        return Err("Không tìm thấy ô vật phẩm.".to_string());
    };
    stack_item_identity(stack).ok_or_else(|| "Ô vật phẩm đã chọn đang trống.".to_string())
}

fn find_player_slot_in_container(
    all_slots: &[ItemStack],
    container_len: usize,
    source: &str,
    orig_slot: usize,
    wanted_ident: &(String, Option<String>),
) -> Option<usize> {
    let src = source.trim().to_lowercase();
    // Direct index if not pulled from PV
    if src == "inventory" {
        let off = if orig_slot >= 9 && orig_slot <= 35 {
            orig_slot - 9
        } else {
            orig_slot
        };
        let s = container_len + off;
        if let Some(st) = all_slots.get(s)
            && !st.is_empty()
        {
            return Some(s);
        }
    } else if src == "hotbar" {
        let off = if orig_slot >= 36 && orig_slot <= 44 {
            orig_slot - 36
        } else {
            orig_slot
        };
        let s = container_len + 27 + off;
        if let Some(st) = all_slots.get(s)
            && !st.is_empty()
        {
            return Some(s);
        }
    }

    // Fallback or PV-pulled item: scan player's 36 slots by exact (item_id, custom_name)
    for (i, st) in all_slots.iter().enumerate().skip(container_len).take(36) {
        if let Some(id) = stack_item_identity(st)
            && id.0.eq_ignore_ascii_case(&wanted_ident.0)
            && id.1.as_deref().unwrap_or("").eq_ignore_ascii_case(wanted_ident.1.as_deref().unwrap_or(""))
        {
            return Some(i);
        }
    }
    None
}

/// Parses `(progress_current, progress_target)` for a Guild quest from its lore
/// (preferring lines with `"Tiến độ"` / `"progress"` so it never confuses `"Phiếu skip: 0/3"`)
/// or falls back to the first numeric target in its title (`"Guild đào 2.500 block"` -> `(0, 2500)`).
fn parse_guild_quest_progress(title: &str, lore: &[String]) -> (u32, u32) {
    let parse_num = |raw: &str| -> Option<u32> {
        let trimmed = raw.trim();
        if !trimmed.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            return None;
        }
        let digits: String = trimmed.chars().filter(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() {
            None
        } else {
            digits.parse::<u32>().ok()
        }
    };
    let parse_ratio_line = |line: &str| -> Option<(u32, u32)> {
        let (lhs, rhs) = line.split_once('/')?;
        let cur_tok = lhs
            .split(|c: char| c.is_whitespace() || c == ':' || c == '(' || c == '[')
            .rfind(|t| !t.is_empty())?;
        let tgt_tok = rhs
            .split(|c: char| c.is_whitespace() || c == ')' || c == ']' || c == '%')
            .find(|t| !t.is_empty())?;
        let cur = parse_num(cur_tok)?;
        let tgt = parse_num(tgt_tok)?;
        if tgt > 0 { Some((cur.min(tgt), tgt)) } else { None }
    };

    // Pass 1: Explicit progress lines ("Tiến độ: 7/15", "Tiến độ Guild: 0/2500", "Tiến độ cá nhân: 0/1000")
    for line in lore {
        let lower = line.to_lowercase();
        if (lower.contains("tiến độ") || lower.contains("tien do") || lower.contains("progress"))
            && let Some(pair) = parse_ratio_line(line)
        {
            return pair;
        }
    }
    // Pass 2: Any other `cur/tgt` ratio line that is NOT skip-vote / slot metadata
    for line in lore {
        let lower = line.to_lowercase();
        if lower.contains("phiếu")
            || lower.contains("phieu")
            || lower.contains("skip")
            || lower.contains("vote")
        {
            continue;
        }
        if let Some(pair) = parse_ratio_line(line) {
            return pair;
        }
    }
    // Pass 3: Extract numeric goal from quest title (e.g. "Enchant 15 lần", "Guild đào 2.500 block tại mine93")
    for tok in title.split_whitespace() {
        if let Some(n) = parse_num(tok)
            && n > 0
        {
            return (0, n);
        }
    }
    (0, 0)
}

/// Parses remaining required iterations/count for a Guild quest (`progress_target - progress_current`).
fn parse_guild_quest_remaining(mission: &GuildMissionDto) -> Option<u32> {
    if mission.progress_target > 0 {
        return Some(mission.progress_target.saturating_sub(mission.progress_current));
    }
    let (cur, tgt) = parse_guild_quest_progress(&mission.title, &mission.lore);
    if tgt > 0 {
        Some(tgt.saturating_sub(cur))
    } else {
        None
    }
}

/// Updates `manager.guild_active[acc_id]` (preserving `completed_quests`) and broadcasts state.
#[allow(clippy::too_many_arguments)]
fn set_guild_active_status(
    manager: &Arc<BotManager>,
    acc_id: &str,
    username: &str,
    scope: &str,
    state: &str,
    current_quest: Option<String>,
    current_kind: Option<String>,
    progress_current: u32,
    progress_target: u32,
    status_text: impl Into<String>,
    next_check_secs: u64,
) {
    let now_str = Local::now().format("%H:%M:%S").to_string();
    let text = status_text.into();
    {
        let mut map = manager.guild_active.lock();
        let entry = map
            .entry(acc_id.to_string())
            .or_insert_with(|| GuildActiveStatusDto {
                account_id: acc_id.to_string(),
                username: username.to_string(),
                running: true,
                scope: scope.to_string(),
                state: state.to_string(),
                current_quest: None,
                current_kind: None,
                progress_current: 0,
                progress_target: 0,
                completed_quests: Vec::new(),
                completed_total: 0,
                stalled_quests: Vec::new(),
                status_text: String::new(),
                next_check_secs: 0,
                updated_at: now_str.clone(),
            });
        entry.username = username.to_string();
        entry.running = true;
        entry.scope = scope.to_string();
        entry.state = state.to_string();
        entry.current_quest = current_quest;
        entry.current_kind = current_kind;
        entry.progress_current = progress_current;
        entry.progress_target = progress_target;
        entry.status_text = text;
        entry.next_check_secs = next_check_secs;
        entry.updated_at = now_str;
    }
    manager.emit_state();
}

/// Live-updates BOTH `manager.guild_active[acc_id]` AND the matching mission card inside
/// `manager.guild_scans[acc_id]` so the progress bar and `✓ Đã làm xong` state update in real time!
#[allow(clippy::too_many_arguments)]
fn update_guild_live_progress(
    manager: &Arc<BotManager>,
    acc_id: &str,
    username: &str,
    scope: &str,
    slot_0based: usize,
    quest_title: &str,
    quest_kind: &str,
    cur: u32,
    target: u32,
    mark_completed: bool,
    status_text: impl Into<String>,
) {
    let clamped_cur = if target > 0 { cur.min(target) } else { cur };
    let is_done = mark_completed || (target > 0 && clamped_cur >= target);
    let now_str = Local::now().format("%H:%M:%S").to_string();
    let text = status_text.into();

    {
        let mut active_map = manager.guild_active.lock();
        let entry = active_map
            .entry(acc_id.to_string())
            .or_insert_with(|| GuildActiveStatusDto {
                account_id: acc_id.to_string(),
                username: username.to_string(),
                running: true,
                scope: scope.to_string(),
                state: "working".to_string(),
                current_quest: Some(quest_title.to_string()),
                current_kind: Some(quest_kind.to_string()),
                progress_current: clamped_cur,
                progress_target: target,
                completed_quests: Vec::new(),
                completed_total: 0,
                stalled_quests: Vec::new(),
                status_text: text.clone(),
                next_check_secs: 0,
                updated_at: now_str.clone(),
            });
        entry.running = true;
        entry.scope = scope.to_string();
        entry.state = "working".to_string();
        entry.current_quest = Some(quest_title.to_string());
        entry.current_kind = Some(quest_kind.to_string());
        entry.progress_current = clamped_cur;
        entry.progress_target = target;
        entry.status_text = text;
        entry.next_check_secs = 0;
        entry.updated_at = now_str;
        if is_done {
            if !entry
                .completed_quests
                .iter()
                .any(|q| q.eq_ignore_ascii_case(quest_title))
            {
                entry.completed_quests.push(quest_title.to_string());
                if entry.completed_quests.len() > 24 {
                    entry.completed_quests.remove(0);
                }
            }
            entry.completed_total = entry.completed_quests.len() as u32;
        }
    }

    {
        let mut scans = manager.guild_scans.lock();
        if let Some(scan) = scans.get_mut(acc_id) {
            let patch_mission = |m: &mut GuildMissionDto| {
                if m.slot_0based != slot_0based {
                    return;
                }
                m.progress_current = clamped_cur;
                if target > 0 {
                    m.progress_target = target;
                }
                if is_done {
                    m.completed = true;
                }
                if target > 0 {
                    let ratio_str = format!("{clamped_cur}/{target}");
                    for line in &mut m.lore {
                        let lower = line.to_lowercase();
                        if (lower.contains("tiến độ")
                            || lower.contains("tien do")
                            || lower.contains("progress"))
                            && let Some((prefix, _)) = line.split_once(':')
                        {
                            *line = format!("{prefix}: {ratio_str}");
                            break;
                        }
                    }
                }
            };
            if let Some(ref mut s) = scan.shared {
                patch_mission(s);
            }
            for pm in &mut scan.personal {
                patch_mission(pm);
            }
            if let Some(ref mut sv) = scan.server {
                patch_mission(sv);
            }
        }
    }

    manager.emit_state();
}

/// Syncs completed quests from an authoritative Guild NPC scan into `guild_active[acc_id]`,
/// clearing old completed badges if a quest refreshed back to incomplete!
fn sync_guild_completed_from_scan(
    manager: &Arc<BotManager>,
    acc_id: &str,
    scan: &GuildScanDto,
    scope: &str,
) {
    let missions: Vec<&GuildMissionDto> = match scope {
        "shared" => scan.shared.iter().collect(),
        "server" => scan.server.iter().collect(),
        _ => scan.personal.iter().collect(),
    };
    let mut map = manager.guild_active.lock();
    if let Some(entry) = map.get_mut(acc_id) {
        for m in missions {
            if m.completed {
                if !entry
                    .completed_quests
                    .iter()
                    .any(|q| q.eq_ignore_ascii_case(&m.title))
                {
                    entry.completed_quests.push(m.title.clone());
                    if entry.completed_quests.len() > 24 {
                        entry.completed_quests.remove(0);
                    }
                }
            } else if m.progress_current == 0 {
                // Quest refreshed with the same title -> remove stale completed pill so user sees fresh quest!
                entry
                    .completed_quests
                    .retain(|q| !q.eq_ignore_ascii_case(&m.title));
            }
        }
        entry.completed_total = entry.completed_quests.len() as u32;
    }
}

/// Strict whitelist of ONLY real Minecraft tools / weapons / armor for Guild Enchant & Reforge.
/// NEVER picks blocks (`oak_wood`, `spruce_wood`, etc.), vouchers (`paper`), event items (`nether_star`,
/// `sugar`, `pumpkin_seeds`), or `player_head`!
fn guild_strict_tool_score(item_id: &str) -> u8 {
    if item_id.ends_with("_pickaxe") {
        5
    } else if item_id.ends_with("_sword") {
        4
    } else if item_id.ends_with("_helmet")
        || item_id.ends_with("_chestplate")
        || item_id.ends_with("_leggings")
        || item_id.ends_with("_boots")
    {
        3
    } else if item_id.ends_with("_axe")
        || item_id.ends_with("_shovel")
        || item_id.ends_with("_hoe")
    {
        2
    } else if matches!(
        item_id,
        "bow" | "crossbow" | "trident" | "mace" | "elytra" | "shield" | "fishing_rod" | "shears"
    ) {
        1
    } else {
        0
    }
}

/// Picks the best untried strict tool/weapon/armor slot inside an open container's player
/// inventory (`container_len..container_len + 36`), skipping any item identity in `rejected_items`.
/// Strictly rejects ALL blocks and non-tool items.
fn pick_next_guild_gear_slot(
    all_slots: &[azalea::inventory::ItemStack],
    container_len: usize,
    rejected_items: &HashSet<(String, Option<String>)>,
) -> Option<(usize, String, (String, Option<String>))> {
    let mut best: Option<(usize, u8, bool, bool, String, (String, Option<String>))> = None;
    for offset in 0..36usize {
        let idx = container_len + offset;
        let Some(st) = all_slots.get(idx) else {
            continue;
        };
        if st.is_empty() || st.count() != 1 {
            continue;
        }
        let Some((item_id, cname)) = stack_item_identity(st) else {
            continue;
        };
        let sc = guild_strict_tool_score(&item_id);
        if sc == 0 {
            continue;
        }
        let ident = (item_id.clone(), cname.clone());
        if rejected_items.contains(&ident) {
            continue;
        }
        let has_custom = cname.is_some();
        let is_hotbar = offset >= 27;
        let label = cname.unwrap_or(item_id);
        let better = match &best {
            None => true,
            Some((_, bsc, bcustom, bhb, _, _)) => {
                (sc, has_custom, is_hotbar) > (*bsc, *bcustom, *bhb)
            }
        };
        if better {
            best = Some((idx, sc, has_custom, is_hotbar, label, ident));
        }
    }
    best.map(|(idx, _, _, _, label, ident)| (idx, label, ident))
}

fn guild_item_changed(before: &ItemStack, after: &ItemStack) -> bool {
    before != after || item_slot_fingerprint(before) != item_slot_fingerprint(after)
}

/// Returns `true` when the player's container cursor (`Inventory.carried`) is empty.
fn is_cursor_carried_empty(bot: &Client) -> bool {
    bot.get_component::<Inventory>()
        .map(|inv| inv.carried.is_empty())
        .unwrap_or(true)
}

/// Finds a VERIFIED EMPTY slot inside the player's 36 inventory slots (last 36 slots of `all_slots`).
/// Checks `preferred_slot` first (ONLY if it is inside the player's 36 slots AND currently empty!),
/// then hotbar, then main inventory. NEVER returns a non-empty slot so placing a carried item can
/// never swap another item onto the cursor!
fn find_empty_player_inv_slot(all_slots: &[ItemStack], preferred_slot: Option<usize>) -> Option<usize> {
    if all_slots.len() < 36 {
        return None;
    }
    let container_len = all_slots.len() - 36;
    if let Some(pref) = preferred_slot
        && pref >= container_len
        && pref < all_slots.len()
        && all_slots[pref].is_empty()
    {
        return Some(pref);
    }
    // Hotbar first (last 9 slots), then main inventory (27 slots)
    for idx in (container_len + 27)..all_slots.len() {
        if all_slots[idx].is_empty() {
            return Some(idx);
        }
    }
    for idx in container_len..(container_len + 27) {
        if all_slots[idx].is_empty() {
            return Some(idx);
        }
    }
    None
}

/// Safely puts any item currently held on the cursor (`Inventory.carried`) into a VERIFIED EMPTY
/// player inventory slot. NEVER clicks outside the container or swaps with an occupied slot.
async fn safe_put_carried_back_to_empty_slot(
    bot: &Client,
    handle: &ContainerHandleRef,
    preferred_slot: Option<usize>,
) -> bool {
    if is_cursor_carried_empty(bot) {
        return true;
    }
    for _ in 0..4 {
        if !bot.logged_in() || handle.id() == 0 {
            return is_cursor_carried_empty(bot);
        }
        let all_slots = handle.slots().unwrap_or_default();
        let Some(empty_slot) = find_empty_player_inv_slot(&all_slots, preferred_slot) else {
            return false;
        };
        handle.left_click(empty_slot);
        sleep(Duration::from_millis(180)).await;
        let deadline = Instant::now() + Duration::from_millis(750);
        while Instant::now() < deadline {
            if is_cursor_carried_empty(bot) {
                break;
            }
            sleep(Duration::from_millis(35)).await;
        }
        if is_cursor_carried_empty(bot) {
            sleep(Duration::from_millis(140)).await;
            if is_cursor_carried_empty(bot) {
                return true;
            }
        }
    }
    is_cursor_carried_empty(bot)
}

/// Safely places an item from `player_slot` into table slot `item_slot_0` and verifies that:
/// 1) `item_slot_0` actually holds the item, AND
/// 2) the cursor (`Inventory.carried`) is completely empty.
/// If placement fails or is rejected by the server, immediately puts the carried item back into a
/// verified empty player slot so closing the GUI can NEVER drop the item on the ground!
async fn safe_place_item_into_table_slot(
    bot: &Client,
    runner: &Arc<AccountRunner>,
    handle: &ContainerHandleRef,
    player_slot: usize,
    item_slot_0: usize,
) -> bool {
    if !is_cursor_carried_empty(bot)
        && !safe_put_carried_back_to_empty_slot(bot, handle, Some(player_slot)).await
    {
        return false;
    }

    // Track active table item BEFORE clicking so any concurrent stop/cancel waits for retrieval!
    runner.inner.lock().active_table_item_slot = Some((item_slot_0, player_slot));

    handle.left_click(player_slot);
    sleep(Duration::from_millis(180)).await;
    let pick_deadline = Instant::now() + Duration::from_millis(850);
    while Instant::now() < pick_deadline {
        let src_empty = handle
            .slots()
            .and_then(|s| s.get(player_slot).cloned())
            .is_some_and(|st| st.is_empty());
        if !is_cursor_carried_empty(bot) || src_empty {
            break;
        }
        sleep(Duration::from_millis(35)).await;
    }

    // If cursor is still empty, check if table already has it or abort cleanly
    if is_cursor_carried_empty(bot) {
        let already_in_table = handle
            .contents()
            .and_then(|c| c.get(item_slot_0).cloned())
            .is_some_and(|s| !s.is_empty());
        if already_in_table {
            return true;
        }
        runner.inner.lock().active_table_item_slot = None;
        return false;
    }

    handle.left_click(item_slot_0);
    sleep(Duration::from_millis(220)).await;
    let place_deadline = Instant::now() + Duration::from_millis(1000);
    while Instant::now() < place_deadline {
        let table_has = handle
            .contents()
            .and_then(|c| c.get(item_slot_0).cloned())
            .is_some_and(|s| !s.is_empty());
        if table_has && is_cursor_carried_empty(bot) {
            break;
        }
        sleep(Duration::from_millis(35)).await;
    }

    // Settle briefly and verify server didn't bounce the item back onto cursor
    sleep(Duration::from_millis(160)).await;
    let placed_ok = handle
        .contents()
        .and_then(|c| c.get(item_slot_0).cloned())
        .is_some_and(|s| !s.is_empty())
        && is_cursor_carried_empty(bot);
    if placed_ok {
        return true;
    }

    // Placement rejected or lagged: NEVER leave item on cursor!
    if !is_cursor_carried_empty(bot) {
        let _ = safe_put_carried_back_to_empty_slot(bot, handle, Some(player_slot)).await;
    }
    let table_empty = handle
        .contents()
        .and_then(|c| c.get(item_slot_0).cloned())
        .is_none_or(|s| s.is_empty());
    if table_empty && is_cursor_carried_empty(bot) {
        runner.inner.lock().active_table_item_slot = None;
    }
    false
}

/// Core verified anti-drop retrieval for any Enchant / Reforge table slot.
/// Runs to completion even if `runner.is_task_cancelled()` is true!
/// Verifies BOTH:
///   1) `handle.contents()[item_slot_0]` is EMPTY, AND
///   2) `Inventory.carried` (cursor) is EMPTY
/// after a settle window, BEFORE clearing `active_table_item_slot` and returning `true`.
/// NEVER clicks outside the container, NEVER sends `ThrowClick`, and NEVER clicks `player_slot`
/// unless the cursor genuinely holds an item and the destination slot is verified empty!
async fn safe_retrieve_item_from_table_core(
    bot: &Client,
    runner: &Arc<AccountRunner>,
    handle: &ContainerHandleRef,
    item_slot_0: usize,
    preferred_player_slot: Option<usize>,
) -> bool {
    let table_slot_has_item = || {
        handle
            .contents()
            .and_then(|c| c.get(item_slot_0).cloned())
            .is_some_and(|s| !s.is_empty())
    };

    for attempt in 1..=6u8 {
        if !bot.logged_in() {
            runner.inner.lock().active_table_item_slot = None;
            return true;
        }
        if handle.id() == 0 {
            if !is_cursor_carried_empty(bot) {
                let _ = safe_put_carried_back_to_empty_slot(bot, handle, preferred_player_slot).await;
            }
            runner.inner.lock().active_table_item_slot = None;
            return is_cursor_carried_empty(bot);
        }

        // Step 1: Always clear anything sitting on the cursor into a verified EMPTY player slot first!
        if !is_cursor_carried_empty(bot) {
            let _ = safe_put_carried_back_to_empty_slot(bot, handle, preferred_player_slot).await;
        }

        // Step 2: Check if BOTH table slot and cursor are empty — settle 220ms and double-verify!
        if !table_slot_has_item() && is_cursor_carried_empty(bot) {
            sleep(Duration::from_millis(220)).await;
            if !table_slot_has_item() && is_cursor_carried_empty(bot) {
                runner.inner.lock().active_table_item_slot = None;
                return true;
            }
        }

        // Step 3: Item is still in `item_slot_0` and cursor is confirmed empty -> retrieve!
        if table_slot_has_item() && is_cursor_carried_empty(bot) {
            if attempt <= 2 {
                // Prefer shift-click first and wait generously (up to 1200ms) for high-ping servers
                // so we NEVER fire a premature left-click onto an already-returned slot!
                handle.shift_click(item_slot_0);
                sleep(Duration::from_millis(260)).await;
                let deadline = Instant::now() + Duration::from_millis(1000);
                while Instant::now() < deadline {
                    if !table_slot_has_item() && is_cursor_carried_empty(bot) {
                        break;
                    }
                    sleep(Duration::from_millis(40)).await;
                }
            } else {
                // Fallback manual pick-and-place ONLY if we first confirm an EMPTY player slot exists!
                let all_slots = handle.slots().unwrap_or_default();
                if find_empty_player_inv_slot(&all_slots, preferred_player_slot).is_some() {
                    handle.left_click(item_slot_0);
                    sleep(Duration::from_millis(240)).await;
                    let pick_deadline = Instant::now() + Duration::from_millis(750);
                    while Instant::now() < pick_deadline {
                        if !is_cursor_carried_empty(bot) || !table_slot_has_item() {
                            break;
                        }
                        sleep(Duration::from_millis(35)).await;
                    }
                    // ONLY place into player inventory if the cursor ACTUALLY holds the item!
                    if !is_cursor_carried_empty(bot) {
                        let _ = safe_put_carried_back_to_empty_slot(bot, handle, preferred_player_slot).await;
                    }
                } else {
                    // Inventory full — retry shift-click safely instead of picking up onto cursor
                    handle.shift_click(item_slot_0);
                    sleep(Duration::from_millis(400)).await;
                }
            }
        }

        sleep(Duration::from_millis(150)).await;
    }

    let ok = !table_slot_has_item() && is_cursor_carried_empty(bot);
    runner.inner.lock().active_table_item_slot = None;
    ok
}

#[allow(clippy::too_many_arguments)]
async fn safe_retrieve_item_from_table(
    bot: &Client,
    runner: &Arc<AccountRunner>,
    handle: &ContainerHandleRef,
    item_slot_0: usize,
    preferred_player_slot: Option<usize>,
    manager: &Arc<BotManager>,
    acc_id: &str,
    username: &str,
    table_label: &str,
) -> bool {
    let had_item = handle
        .contents()
        .and_then(|c| c.get(item_slot_0).cloned())
        .is_some_and(|s| !s.is_empty())
        || !is_cursor_carried_empty(bot);
    let ok = safe_retrieve_item_from_table_core(
        bot,
        runner,
        handle,
        item_slot_0,
        preferred_player_slot,
    )
    .await;
    if had_item {
        if ok {
            manager.log_acc(
                acc_id,
                username,
                "system",
                format!("🛡️ {table_label}: đã tự động lấy lại vật phẩm an toàn về túi đồ trước khi đóng bàn."),
            );
        } else {
            manager.log_acc(
                acc_id,
                username,
                "warn",
                format!(
                    "⚠️ {table_label}: chưa xác nhận lấy lại được vật phẩm khỏi ô {} sau 6 lần thử (túi đồ có thể đầy) — hãy kiểm tra túi đồ!",
                    item_slot_0 + 1
                ),
            );
        }
    }
    ok
}

#[allow(clippy::too_many_arguments)]
async fn safe_retrieve_open_inventory_and_close(
    bot: &Client,
    runner: &Arc<AccountRunner>,
    item_slot_0: usize,
    preferred_player_slot: Option<usize>,
    manager: &Arc<BotManager>,
    acc_id: &str,
    username: &str,
    table_label: &str,
) {
    let handle = bot.get_inventory();
    if handle.id() != 0 {
        let _ = safe_retrieve_item_from_table(
            bot,
            runner,
            &handle,
            item_slot_0,
            preferred_player_slot,
            manager,
            acc_id,
            username,
            table_label,
        )
        .await;
        sleep(Duration::from_millis(160)).await;
        handle.close();
        sleep(Duration::from_millis(150)).await;
    } else if !is_cursor_carried_empty(bot) {
        let _ = safe_put_carried_back_to_empty_slot(bot, &handle, preferred_player_slot).await;
    }
    runner.inner.lock().active_table_item_slot = None;
}

async fn safe_retrieve_open_inventory_and_close_raw(
    bot: &Client,
    runner: &Arc<AccountRunner>,
    item_slot_0: usize,
    preferred_player_slot: Option<usize>,
) {
    let handle = bot.get_inventory();
    if handle.id() != 0 {
        let _ = safe_retrieve_item_from_table_core(
            bot,
            runner,
            &handle,
            item_slot_0,
            preferred_player_slot,
        )
        .await;
        sleep(Duration::from_millis(160)).await;
        handle.close();
        sleep(Duration::from_millis(150)).await;
    } else if !is_cursor_carried_empty(bot) {
        let _ = safe_put_carried_back_to_empty_slot(bot, &handle, preferred_player_slot).await;
    }
    runner.inner.lock().active_table_item_slot = None;
}

/// Runs an Enchant Guild quest COMPLETELY ISOLATED from the standalone Enchant feature:
/// - Keeps `rt.phase == "guild_task"` throughout (never touches `"enchanting"`).
/// - Never writes to `manager.enchant_active` or `manager.enchant_table_scans`.
/// - Automatically tries ALL gear items in inventory (switching immediately if an item cannot be
///   enchanted) and verifies real fingerprint changes before counting rolls.
/// Returns `(rolls_done, stall_reason)`.
#[allow(clippy::too_many_arguments)]
async fn run_guild_enchant_quest(
    bot: &Client,
    manager: &Arc<BotManager>,
    runner: &Arc<AccountRunner>,
    session_id: u64,
    tasks: &TaskSettings,
    acc: &AccountConfig,
    scope: &str,
    slot_0based: usize,
    quest_title: &str,
    initial_cur: u32,
    target_total: u32,
) -> (usize, Option<String>) {
    let target_eff = if target_total > 0 {
        target_total
    } else {
        initial_cur.saturating_add(15)
    };
    let target_rolls = target_eff.saturating_sub(initial_cur).clamp(1, 500) as usize;
    update_guild_live_progress(
        manager,
        &acc.id,
        &acc.username,
        scope,
        slot_0based,
        quest_title,
        "enchant",
        initial_cur,
        target_eff,
        false,
        format!("Đang đi tới bàn Enchant ({initial_cur}/{target_eff})..."),
    );
    manager.log_acc(
        &acc.id,
        &acc.username,
        "system",
        format!(
            "🏰 Guild Enchant [{quest_title}]: tiến độ {initial_cur}/{target_eff} (cần roll {target_rolls} lần) — đang đi tới bàn Enchant..."
        ),
    );

    let Some(handle) =
        open_enchant_table(bot, manager, runner, session_id, tasks, &acc.id, &acc.username).await
    else {
        manager.log_acc(
            &acc.id,
            &acc.username,
            "warn",
            "🏰 Guild Enchant: không mở được bàn Enchant tại Map 1.",
        );
        return (0, Some("Không mở được bàn Enchant tại Map 1".to_string()));
    };

    sleep(Duration::from_millis(450)).await;
    let item_slot_0 = 22usize;
    let reroll_slot_0 = 40usize;
    let delay_ms = tasks.enchant_roll_delay_ms.clamp(80, 5000);

    let mut rejected_items: HashSet<(String, Option<String>)> = HashSet::new();
    let mut rolls_done = 0usize;
    let mut stall_reason: Option<String> = None;
    let mut current_player_slot: Option<usize> = None;

    'try_gear: while rolls_done < target_rolls {
        if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
            break;
        }
        let all_slots = handle.slots().unwrap_or_default();
        let container_len = all_slots.len().saturating_sub(36);
        let Some((player_slot, item_label, item_ident)) =
            pick_next_guild_gear_slot(&all_slots, container_len, &rejected_items)
        else {
            let reason = if rejected_items.is_empty() {
                "Không có dụng cụ hợp lệ trong túi đồ để Enchant".to_string()
            } else {
                "Các dụng cụ trong túi không Enchant được hoặc thiếu XP".to_string()
            };
            manager.log_acc(&acc.id, &acc.username, "warn", format!("🏰 Guild Enchant: {reason}."));
            stall_reason = Some(reason);
            break;
        };

        manager.log_acc(
            &acc.id,
            &acc.username,
            "system",
            format!("🏰 Guild Enchant: đặt [{item_label}] vào bàn và roll ({rolls_done}/{target_rolls})..."),
        );
        let cur_now = initial_cur.saturating_add(rolls_done as u32).min(target_eff);
        update_guild_live_progress(
            manager,
            &acc.id,
            &acc.username,
            scope,
            slot_0based,
            quest_title,
            "enchant",
            cur_now,
            target_eff,
            false,
            format!("Đang Enchant [{item_label}] • {cur_now}/{target_eff}"),
        );

        current_player_slot = Some(player_slot);
        if !safe_place_item_into_table_slot(bot, runner, &handle, player_slot, item_slot_0).await {
            manager.log_acc(
                &acc.id,
                &acc.username,
                "warn",
                format!("⏭ Guild Enchant: không thể đặt [{item_label}] vào bàn — đã trả lại túi đồ an toàn, thử dụng cụ khác."),
            );
            rejected_items.insert(item_ident);
            continue 'try_gear;
        }

        let mut item_verified_valid = false;
        let mut no_fp_change_streak = 0u8;

        while rolls_done < target_rolls {
            if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
                break 'try_gear;
            }
            let contents = handle.contents().unwrap_or_default();
            let Some(cur_st) = contents.get(item_slot_0) else {
                let _ = safe_put_carried_back_to_empty_slot(bot, &handle, current_player_slot).await;
                runner.inner.lock().active_table_item_slot = None;
                rejected_items.insert(item_ident);
                continue 'try_gear;
            };
            if cur_st.is_empty() {
                let _ = safe_put_carried_back_to_empty_slot(bot, &handle, current_player_slot).await;
                runner.inner.lock().active_table_item_slot = None;
                rejected_items.insert(item_ident);
                continue 'try_gear;
            }

            let seq_before = runner.slot22_seq.load(Ordering::SeqCst);
            let before_stack = cur_st.clone();
            let click_t0 = Instant::now();
            handle.left_click(reroll_slot_0);

            let mut fp_changed = false;
            let mut seq_bumped = false;
            let sync_deadline = Instant::now() + Duration::from_millis(1400);
            while Instant::now() < sync_deadline {
                if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
                    break;
                }
                if runner.slot22_seq.load(Ordering::SeqCst) > seq_before {
                    seq_bumped = true;
                    sleep(Duration::from_millis(40)).await;
                    fp_changed = handle
                        .contents()
                        .and_then(|c| c.get(item_slot_0).cloned())
                        .filter(|s| !s.is_empty())
                        .is_some_and(|s| guild_item_changed(&before_stack, &s));
                    break;
                }
                let live_changed = handle
                    .contents()
                    .and_then(|c| c.get(item_slot_0).cloned())
                    .filter(|s| !s.is_empty())
                    .is_some_and(|s| guild_item_changed(&before_stack, &s));
                if live_changed {
                    fp_changed = true;
                    break;
                }
                sleep(Duration::from_millis(18)).await;
            }

            if fp_changed {
                item_verified_valid = true;
                no_fp_change_streak = 0;
                rolls_done += 1;
                let live_cur = initial_cur.saturating_add(rolls_done as u32).min(target_eff);
                let done_now = live_cur >= target_eff;
                update_guild_live_progress(
                    manager,
                    &acc.id,
                    &acc.username,
                    scope,
                    slot_0based,
                    quest_title,
                    "enchant",
                    live_cur,
                    target_eff,
                    done_now,
                    if done_now {
                        format!("✓ Đã làm xong [{quest_title}] ({live_cur}/{target_eff})")
                    } else {
                        format!("Đang Enchant [{item_label}] • {live_cur}/{target_eff}")
                    },
                );
                if rolls_done == target_rolls || rolls_done % 5 == 0 {
                    manager.log_acc(
                        &acc.id,
                        &acc.username,
                        "system",
                        format!("🏰 Guild Enchant [{quest_title}]: tiến độ {live_cur}/{target_eff}."),
                    );
                }
            } else {
                no_fp_change_streak = no_fp_change_streak.saturating_add(1);
                // If an UNVERIFIED item fails 2 clicks without changing its lore/enchants, it cannot be enchanted -> swap!
                if !item_verified_valid && no_fp_change_streak >= 2 {
                    manager.log_acc(
                        &acc.id,
                        &acc.username,
                        "warn",
                        format!(
                            "⏭ Guild Enchant: [{item_label}] không thể Enchant (không đổi thuộc tính) — tự đổi sang món đồ khác trong túi!"
                        ),
                    );
                    rejected_items.insert(item_ident);
                    if !safe_retrieve_item_from_table(
                        bot,
                        runner,
                        &handle,
                        item_slot_0,
                        current_player_slot,
                        manager,
                        &acc.id,
                        &acc.username,
                        "Guild Enchant",
                    )
                    .await
                    {
                        break 'try_gear;
                    }
                    continue 'try_gear;
                }
                // Verified item stopped changing for 3 clicks -> genuinely out of XP/materials
                if item_verified_valid && no_fp_change_streak >= 3 {
                    let reason = format!(
                        "Dừng ở {rolls_done}/{target_rolls} lần (thiếu XP/nguyên liệu Enchant)"
                    );
                    manager.log_acc(&acc.id, &acc.username, "warn", format!("🏰 Guild Enchant: {reason}."));
                    stall_reason = Some(reason);
                    break 'try_gear;
                }
                let _ = seq_bumped;
            }

            let elapsed = click_t0.elapsed();
            if elapsed < Duration::from_millis(delay_ms) {
                sleep(Duration::from_millis(delay_ms) - elapsed).await;
            }
        }
    }

    // ALWAYS retrieve any remaining item from table & cursor back into player inventory BEFORE closing!
    let _ = safe_retrieve_item_from_table(
        bot,
        runner,
        &handle,
        item_slot_0,
        current_player_slot,
        manager,
        &acc.id,
        &acc.username,
        "Guild Enchant",
    )
    .await;
    sleep(Duration::from_millis(150)).await;
    handle.close();
    sleep(Duration::from_millis(250)).await;

    let final_cur = initial_cur.saturating_add(rolls_done as u32).min(target_eff);
    manager.log_acc(
        &acc.id,
        &acc.username,
        if final_cur >= target_eff { "success" } else { "warn" },
        format!(
            "🏰 Guild Enchant [{quest_title}]: đạt {final_cur}/{target_eff} — chuẩn bị về NPC Guild kiểm tra."
        ),
    );
    (rolls_done, stall_reason)
}

/// Runs a Reforge Guild quest COMPLETELY ISOLATED from the standalone Reforge feature:
/// - Keeps `rt.phase == "guild_task"` throughout (never touches `"reforging"`).
/// - Never writes to `manager.reforge_active` or `manager.reforge_table_scans`.
/// - Automatically tries ALL gear items in inventory (switching immediately if server says
///   `"Không thể reforge vật phẩm này"` / fingerprint unchanged) and ONLY counts verified rolls!
/// Returns `(rolls_done, stall_reason)`.
#[allow(clippy::too_many_arguments)]
async fn run_guild_reforge_quest(
    bot: &Client,
    manager: &Arc<BotManager>,
    runner: &Arc<AccountRunner>,
    session_id: u64,
    tasks: &TaskSettings,
    acc: &AccountConfig,
    scope: &str,
    slot_0based: usize,
    quest_title: &str,
    initial_cur: u32,
    target_total: u32,
) -> (usize, Option<String>) {
    let target_eff = if target_total > 0 {
        target_total
    } else {
        initial_cur.saturating_add(20)
    };
    let target_rolls = target_eff.saturating_sub(initial_cur).clamp(1, 1000) as usize;
    update_guild_live_progress(
        manager,
        &acc.id,
        &acc.username,
        scope,
        slot_0based,
        quest_title,
        "reforge",
        initial_cur,
        target_eff,
        false,
        format!("Đang đi tới bàn Reforge ({initial_cur}/{target_eff})..."),
    );
    manager.log_acc(
        &acc.id,
        &acc.username,
        "system",
        format!(
            "🏰 Guild Reforge [{quest_title}]: tiến độ {initial_cur}/{target_eff} (cần roll {target_rolls} lần) — đang đi tới bàn Reforge (Map 2)..."
        ),
    );

    let Some(handle) =
        open_reforge_table(bot, manager, runner, session_id, tasks, &acc.id, &acc.username).await
    else {
        manager.log_acc(
            &acc.id,
            &acc.username,
            "warn",
            "🏰 Guild Reforge: không mở được bàn Reforge tại Map 2.",
        );
        return (0, Some("Không mở được bàn Reforge tại Map 2".to_string()));
    };

    sleep(Duration::from_millis(450)).await;
    let item_slot_0 = tasks.reforge_item_slot.min(53);
    let btn_slot_0 = tasks.reforge_button_slot.min(53);
    let delay_ms = tasks.reforge_roll_delay_ms.clamp(80, 5000);

    let mut rejected_items: HashSet<(String, Option<String>)> = HashSet::new();
    let mut rolls_done = 0usize;
    let mut stall_reason: Option<String> = None;
    let mut current_player_slot: Option<usize> = None;

    'try_gear: while rolls_done < target_rolls {
        if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
            break;
        }
        let all_slots = handle.slots().unwrap_or_default();
        let container_len = all_slots.len().saturating_sub(36);
        let Some((player_slot, item_label, item_ident)) =
            pick_next_guild_gear_slot(&all_slots, container_len, &rejected_items)
        else {
            let reason = if rejected_items.is_empty() {
                "Không có dụng cụ hợp lệ trong túi đồ để Reforge".to_string()
            } else {
                "Các dụng cụ trong túi không Reforge được hoặc thiếu tiền".to_string()
            };
            manager.log_acc(&acc.id, &acc.username, "warn", format!("🏰 Guild Reforge: {reason}."));
            stall_reason = Some(reason);
            break;
        };

        manager.log_acc(
            &acc.id,
            &acc.username,
            "system",
            format!("🏰 Guild Reforge: đặt [{item_label}] vào bàn và roll ({rolls_done}/{target_rolls})..."),
        );
        let cur_now = initial_cur.saturating_add(rolls_done as u32).min(target_eff);
        update_guild_live_progress(
            manager,
            &acc.id,
            &acc.username,
            scope,
            slot_0based,
            quest_title,
            "reforge",
            cur_now,
            target_eff,
            false,
            format!("Đang Reforge [{item_label}] • {cur_now}/{target_eff}"),
        );

        current_player_slot = Some(player_slot);
        if !safe_place_item_into_table_slot(bot, runner, &handle, player_slot, item_slot_0).await {
            manager.log_acc(
                &acc.id,
                &acc.username,
                "warn",
                format!("⏭ Guild Reforge: không thể đặt [{item_label}] vào bàn — đã trả lại túi đồ an toàn, thử dụng cụ khác."),
            );
            rejected_items.insert(item_ident);
            continue 'try_gear;
        }

        let mut item_verified_valid = false;
        let mut no_fp_change_streak = 0u8;

        while rolls_done < target_rolls {
            if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
                break 'try_gear;
            }
            let contents = handle.contents().unwrap_or_default();
            let Some(cur_st) = contents.get(item_slot_0) else {
                let _ = safe_put_carried_back_to_empty_slot(bot, &handle, current_player_slot).await;
                runner.inner.lock().active_table_item_slot = None;
                rejected_items.insert(item_ident);
                continue 'try_gear;
            };
            if cur_st.is_empty() {
                let _ = safe_put_carried_back_to_empty_slot(bot, &handle, current_player_slot).await;
                runner.inner.lock().active_table_item_slot = None;
                rejected_items.insert(item_ident);
                continue 'try_gear;
            }

            let seq_before = runner.slot22_seq.load(Ordering::SeqCst);
            let before_stack = cur_st.clone();
            let click_t0 = Instant::now();
            handle.left_click(btn_slot_0);

            let mut fp_changed = false;
            let sync_deadline = Instant::now() + Duration::from_millis(1400);
            while Instant::now() < sync_deadline {
                if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
                    break;
                }
                if item_slot_0 == 22 && runner.slot22_seq.load(Ordering::SeqCst) > seq_before {
                    sleep(Duration::from_millis(40)).await;
                    fp_changed = handle
                        .contents()
                        .and_then(|c| c.get(item_slot_0).cloned())
                        .filter(|s| !s.is_empty())
                        .is_some_and(|s| guild_item_changed(&before_stack, &s));
                    break;
                }
                let live_changed = handle
                    .contents()
                    .and_then(|c| c.get(item_slot_0).cloned())
                    .filter(|s| !s.is_empty())
                    .is_some_and(|s| guild_item_changed(&before_stack, &s));
                if live_changed {
                    fp_changed = true;
                    break;
                }
                sleep(Duration::from_millis(18)).await;
            }

            if fp_changed {
                item_verified_valid = true;
                no_fp_change_streak = 0;
                rolls_done += 1;
                let live_cur = initial_cur.saturating_add(rolls_done as u32).min(target_eff);
                let done_now = live_cur >= target_eff;
                update_guild_live_progress(
                    manager,
                    &acc.id,
                    &acc.username,
                    scope,
                    slot_0based,
                    quest_title,
                    "reforge",
                    live_cur,
                    target_eff,
                    done_now,
                    if done_now {
                        format!("✓ Đã làm xong [{quest_title}] ({live_cur}/{target_eff})")
                    } else {
                        format!("Đang Reforge [{item_label}] • {live_cur}/{target_eff}")
                    },
                );
                if rolls_done == target_rolls || rolls_done % 10 == 0 {
                    manager.log_acc(
                        &acc.id,
                        &acc.username,
                        "system",
                        format!("🏰 Guild Reforge [{quest_title}]: tiến độ {live_cur}/{target_eff}."),
                    );
                }
            } else {
                no_fp_change_streak = no_fp_change_streak.saturating_add(1);
                if !item_verified_valid && no_fp_change_streak >= 2 {
                    manager.log_acc(
                        &acc.id,
                        &acc.username,
                        "warn",
                        format!(
                            "⏭ Guild Reforge: [{item_label}] không thể Reforge (không đổi thuộc tính) — tự đổi sang món đồ khác trong túi!"
                        ),
                    );
                    rejected_items.insert(item_ident);
                    if !safe_retrieve_item_from_table(
                        bot,
                        runner,
                        &handle,
                        item_slot_0,
                        current_player_slot,
                        manager,
                        &acc.id,
                        &acc.username,
                        "Guild Reforge",
                    )
                    .await
                    {
                        break 'try_gear;
                    }
                    continue 'try_gear;
                }
                if item_verified_valid && no_fp_change_streak >= 3 {
                    let reason = format!(
                        "Dừng ở {rolls_done}/{target_rolls} lần (thiếu tiền/nguyên liệu Reforge)"
                    );
                    manager.log_acc(&acc.id, &acc.username, "warn", format!("🏰 Guild Reforge: {reason}."));
                    stall_reason = Some(reason);
                    break 'try_gear;
                }
            }

            let elapsed = click_t0.elapsed();
            if elapsed < Duration::from_millis(delay_ms) {
                sleep(Duration::from_millis(delay_ms) - elapsed).await;
            }
        }
    }

    // ALWAYS retrieve any remaining item from table & cursor back into player inventory BEFORE closing!
    let _ = safe_retrieve_item_from_table(
        bot,
        runner,
        &handle,
        item_slot_0,
        current_player_slot,
        manager,
        &acc.id,
        &acc.username,
        "Guild Reforge",
    )
    .await;
    sleep(Duration::from_millis(150)).await;
    handle.close();
    sleep(Duration::from_millis(250)).await;

    let final_cur = initial_cur.saturating_add(rolls_done as u32).min(target_eff);
    manager.log_acc(
        &acc.id,
        &acc.username,
        if final_cur >= target_eff { "success" } else { "warn" },
        format!(
            "🏰 Guild Reforge [{quest_title}]: đạt {final_cur}/{target_eff} — chuẩn bị về NPC Guild kiểm tra."
        ),
    );
    (rolls_done, stall_reason)
}

/// Runs a Mine Guild quest COMPLETELY ISOLATED inside Guild (`rt.phase == "guild_task"`):
/// - Warps cleanly to the account's mine map (or first released mine map if account is on Sảnh/AFK).
/// - Mines blocks (using silent 360° packet mining if `nuker_mode`, or `/autoclick` + block-change counter).
/// - Live-updates `guild_active` & `guild_scans` progress bar as blocks break.
/// - Cleanly disables `/autoclick` and returns to Guild NPC on completion (or every 120s checkpoint to sync server Guild progress!).
#[allow(clippy::too_many_arguments)]
async fn run_guild_mine_quest(
    bot: &Client,
    manager: &Arc<BotManager>,
    runner: &Arc<AccountRunner>,
    session_id: u64,
    acc: &AccountConfig,
    scope: &str,
    slot_0based: usize,
    quest_title: &str,
    initial_cur: u32,
    target_total: u32,
) -> (usize, bool) {
    let target_eff = if target_total > 0 {
        target_total
    } else {
        initial_cur.saturating_add(500)
    };
    let latest_acc = manager.get_account(&acc.id).unwrap_or_else(|| acc.clone());
    let mut map_cfg = manager.get_map_for_account(&latest_acc);
    if !map_cfg.released || map_cfg.mode != "mine" {
        let fallback_mine = manager
            .store
            .lock()
            .maps
            .iter()
            .find(|m| m.released && m.mode == "mine")
            .cloned();
        if let Some(m) = fallback_mine {
            map_cfg = m;
        } else {
            manager.log_acc(
                &acc.id,
                &acc.username,
                "warn",
                "🏰 Guild Đào block: không tìm thấy map đào nào khả dụng.",
            );
            return (0, true);
        }
    }

    let dest_coord = map_cfg.mine_position;
    let reverse_route = reverse_portal_mine_route(&map_cfg);
    let allow_high_drop = reverse_route.is_some();

    update_guild_live_progress(
        manager,
        &acc.id,
        &acc.username,
        scope,
        slot_0based,
        quest_title,
        "mine",
        initial_cur,
        target_eff,
        false,
        format!("Đang warp tới [{}] để đào ({initial_cur}/{target_eff})...", map_cfg.name),
    );
    manager.log_acc(
        &acc.id,
        &acc.username,
        "system",
        format!(
            "🏰 Guild Đào block [{quest_title}]: tiến độ {initial_cur}/{target_eff} — đang tới [{}]...",
            map_cfg.name
        ),
    );

    // Warp to mine map cleanly without leaving `guild_task` phase
    if bot.position().distance_to(dest_coord.to_vec3()) > 45.0 {
        if is_at_hub(bot.position()) {
            let _ = ensure_in_boxmining_cluster(bot, manager, runner, session_id, true).await;
        }
        let warp_cmd = {
            let s = manager.get_settings().warp_command;
            if s.trim().is_empty() { "/warps".to_string() } else { s }
        };
        let click_slot = reverse_route
            .map(|r| {
                manager
                    .store
                    .lock()
                    .maps
                    .iter()
                    .find(|m| m.id == r.warp_map_id)
                    .map(|m| m.warp_slot)
                    .unwrap_or(r.default_warp_slot)
            })
            .unwrap_or(map_cfg.warp_slot);

        let mut warped = false;
        for attempt in 1..=2u8 {
            if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
                return (0, false);
            }
            let pos_before = bot.position();
            if open_command_gui_raw(bot, runner, session_id, &warp_cmd, 4500)
                .await
                .is_some()
            {
                sleep(Duration::from_millis(250)).await;
                let h = bot.get_inventory();
                h.left_click(click_slot);
                let deadline = Instant::now() + Duration::from_secs(6);
                while Instant::now() < deadline {
                    sleep(Duration::from_millis(160)).await;
                    if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
                        return (0, false);
                    }
                    if bot.position().distance_to(pos_before) > 12.0 {
                        warped = true;
                        break;
                    }
                }
                let h2 = bot.get_inventory();
                if h2.id() != 0 {
                    h2.close();
                }
                if warped {
                    break;
                }
            }
            if attempt == 1 {
                sleep(Duration::from_millis(700)).await;
            }
        }

        if !warped && bot.position().distance_to(dest_coord.to_vec3()) > 450.0 {
            manager.log_acc(
                &acc.id,
                &acc.username,
                "warn",
                format!("🏰 Guild Đào block: không warp được sang [{}].", map_cfg.name),
            );
            return (0, true);
        }

        if let Some(rr) = reverse_route {
            let portal_ok = walk_into_portal_and_wait_teleport(
                bot,
                manager,
                runner,
                session_id,
                rr.portal_coord,
                dest_coord,
                rr.warp_map_label,
                &acc.id,
                &acc.username,
                true,
            )
            .await;
            if !portal_ok {
                return (0, true);
            }
            if let Some(pre_drop) = rr.pre_drop_waypoint {
                let cur_p = bot.position();
                if cur_p.y >= pre_drop.y - 6.0 && cur_p.y > dest_coord.y + 15.0 {
                    let _ = navigate_to_coord_opts(
                        bot,
                        manager,
                        runner,
                        session_id,
                        pre_drop,
                        2.5,
                        &map_cfg.name,
                        false,
                    )
                    .await;
                }
            }
        }
    }

    if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
        return (0, false);
    }

    // Walk to exact mine position
    if bot.position().distance_to(dest_coord.to_vec3()) > 3.0 {
        if bot.position().distance_to(dest_coord.to_vec3()) > 600.0 {
            return (0, true);
        }
        let _ = navigate_to_coord_opts(
            bot,
            manager,
            runner,
            session_id,
            dest_coord,
            2.2,
            &map_cfg.name,
            allow_high_drop,
        )
        .await;
    }

    stop_pathfinding_clean(bot).await;
    bot.walk(WalkDirection::None);
    disable_sprint(bot);
    sleep(Duration::from_millis(450)).await;

    if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
        return (0, false);
    }

    let mut mined_this_run: u32 = 0;
    let remaining_needed = target_eff.saturating_sub(initial_cur).max(1);
    let checkpoint_window = Duration::from_secs(120);
    let mine_started = Instant::now();
    let mut last_emit = Instant::now();
    let use_nuker = latest_acc.nuker_mode;

    if use_nuker {
        // Silent 360° reach packet mining with real air-transition counting
        let range = manager.get_settings().mine.nuker_range.clamp(2.5, 4.5);
        let mut unbreakable: HashSet<BlockPos> = HashSet::new();
        while mined_this_run < remaining_needed && mine_started.elapsed() < checkpoint_window {
            if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
                break;
            }
            let center = bot.position();
            let eye = Vec3::new(center.x, center.y + 1.62, center.z);
            let cx = center.x.floor() as i32;
            let cy = center.y.floor() as i32;
            let cz = center.z.floor() as i32;
            let foot_y = cy - 1;
            let min_x = (center.x - 0.30).floor() as i32;
            let max_x = (center.x + 0.30).floor() as i32;
            let min_z = (center.z - 0.30).floor() as i32;
            let max_z = (center.z + 0.30).floor() as i32;
            let r_i = range.ceil() as i32;

            let candidates: Vec<(BlockPos, azalea::block::BlockState, Direction, f64)> = {
                let world = bot.world();
                let wg = world.read();
                let mut list = Vec::new();
                for dy in -r_i..=r_i {
                    for dx in -r_i..=r_i {
                        for dz in -r_i..=r_i {
                            let bp = BlockPos::new(cx + dx, cy + dy, cz + dz);
                            if bp.y == foot_y
                                && bp.x >= min_x
                                && bp.x <= max_x
                                && bp.z >= min_z
                                && bp.z <= max_z
                            {
                                continue;
                            }
                            if unbreakable.contains(&bp) {
                                continue;
                            }
                            let dist = distance_eye_to_block_aabb(eye, bp);
                            if dist > range {
                                continue;
                            }
                            let Some(st) = wg.get_block_state(bp) else {
                                continue;
                            };
                            if st == azalea::block::BlockState::AIR || st.is_air() {
                                continue;
                            }
                            let bid = Box::<dyn azalea::block::BlockTrait>::from(st).id();
                            if matches!(
                                bid,
                                "bedrock"
                                    | "barrier"
                                    | "water"
                                    | "lava"
                                    | "obsidian"
                                    | "crying_obsidian"
                                    | "end_portal"
                                    | "end_portal_frame"
                                    | "nether_portal"
                            ) {
                                continue;
                            }
                            let (exposed, face) = best_exposed_face_for_block(&wg, eye, bp);
                            if exposed {
                                list.push((bp, st, face, dist));
                            }
                        }
                    }
                }
                list.sort_by(|a, b| a.3.total_cmp(&b.3));
                list
            };

            if candidates.is_empty() {
                unbreakable.clear();
                sleep(Duration::from_millis(250)).await;
                continue;
            }

            let mut broke_any_in_sweep = false;
            for (bp, st, face, _) in candidates.into_iter().take(24) {
                if mined_this_run >= remaining_needed
                    || mine_started.elapsed() >= checkpoint_window
                    || !runner.is_session_valid(bot, session_id)
                    || runner.is_task_cancelled()
                {
                    break;
                }
                ensure_nuker_tool_for_block(bot, runner, st).await;
                let outcome =
                    packet_mine_single_block(bot, runner, session_id, bp, st, face, false, 260)
                        .await;
                if outcome != PacketMineOutcome::Failed {
                    broke_any_in_sweep = true;
                    mined_this_run = mined_this_run.saturating_add(1);
                    let live_cur = initial_cur.saturating_add(mined_this_run).min(target_eff);
                    let done_now = live_cur >= target_eff;
                    if done_now || last_emit.elapsed() >= Duration::from_millis(450) {
                        last_emit = Instant::now();
                        update_guild_live_progress(
                            manager,
                            &acc.id,
                            &acc.username,
                            scope,
                            slot_0based,
                            quest_title,
                            "mine",
                            live_cur,
                            target_eff,
                            done_now,
                            if done_now {
                                format!("✓ Đã làm xong [{quest_title}] ({live_cur}/{target_eff})")
                            } else {
                                format!("Đang đào tại [{}] • {live_cur}/{target_eff}", map_cfg.name)
                            },
                        );
                    }
                } else {
                    unbreakable.insert(bp);
                }
            }
            if !broke_any_in_sweep {
                sleep(Duration::from_millis(250)).await;
            }
        }
    } else {
        // Standard mining via `/autoclick` + real block state change detection under feet!
        let cur_dir = bot.direction();
        let _ = bot.set_direction(cur_dir.0, 88.0);
        sleep(Duration::from_millis(220)).await;

        if let Some(bd) = block_duoi_chan(bot) {
            let st_opt = {
                let world = bot.world();
                let res = world.read().get_block_state(bd);
                res
            };
            if let Some(st) = st_opt {
                let _ = equip_best_tool_for_block(bot, st).await;
            }
        }

        let ac_cmd = manager.get_settings().autoclick_command;
        {
            let mut rt = runner.inner.lock();
            rt.watching_autoclick_chat = true;
            rt.autoclick_confirmed_on = false;
            rt.autoclick_turned_off = false;
            rt.autoclick_need_block = false;
        }
        bot.chat(ac_cmd);
        let ac_deadline = Instant::now() + Duration::from_millis(1200);
        let mut server_ac_on = false;
        while Instant::now() < ac_deadline {
            sleep(Duration::from_millis(80)).await;
            if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
                break;
            }
            let (on, need_blk) = {
                let rt = runner.inner.lock();
                (rt.autoclick_confirmed_on, rt.autoclick_need_block)
            };
            if on {
                server_ac_on = true;
                break;
            }
            if need_blk {
                break;
            }
        }
        runner.inner.lock().watching_autoclick_chat = false;

        let mut last_under_state: Option<azalea::block::BlockState> = None;
        while mined_this_run < remaining_needed && mine_started.elapsed() < checkpoint_window {
            if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
                break;
            }
            if let Some(bd) = block_duoi_chan(bot) {
                let st_opt = {
                    let world = bot.world();
                    let res = world.read().get_block_state(bd);
                    res
                };
                if let Some(st) = st_opt {
                    if !server_ac_on {
                        if st != azalea::block::BlockState::AIR && !st.is_air() {
                            let bid = Box::<dyn azalea::block::BlockTrait>::from(st).id();
                            if bid != "bedrock" && bid != "barrier" {
                                ensure_nuker_tool_for_block(bot, runner, st).await;
                                let out = packet_mine_single_block(
                                    bot,
                                    runner,
                                    session_id,
                                    bd,
                                    st,
                                    Direction::Up,
                                    true,
                                    650,
                                )
                                .await;
                                if out != PacketMineOutcome::Failed {
                                    mined_this_run = mined_this_run.saturating_add(1);
                                }
                            } else {
                                sleep(Duration::from_millis(120)).await;
                            }
                        } else {
                            sleep(Duration::from_millis(100)).await;
                        }
                    } else {
                        if let Some(prev) = last_under_state
                            && prev != st
                        {
                            // Transition to air/bedrock counts as a real mined block under /autoclick
                            let bid = Box::<dyn azalea::block::BlockTrait>::from(st).id();
                            if st == azalea::block::BlockState::AIR
                                || st.is_air()
                                || bid == "bedrock"
                            {
                                mined_this_run = mined_this_run.saturating_add(1);
                            }
                        }
                        last_under_state = Some(st);
                        sleep(Duration::from_millis(90)).await;
                    }
                } else {
                    sleep(Duration::from_millis(120)).await;
                }
            } else {
                sleep(Duration::from_millis(120)).await;
            }

            let live_cur = initial_cur.saturating_add(mined_this_run).min(target_eff);
            let done_now = live_cur >= target_eff;
            if done_now || last_emit.elapsed() >= Duration::from_millis(900) {
                last_emit = Instant::now();
                update_guild_live_progress(
                    manager,
                    &acc.id,
                    &acc.username,
                    scope,
                    slot_0based,
                    quest_title,
                    "mine",
                    live_cur,
                    target_eff,
                    done_now,
                    if done_now {
                        format!("✓ Đã làm xong [{quest_title}] ({live_cur}/{target_eff})")
                    } else {
                        format!("Đang đào tại [{}] • {live_cur}/{target_eff}", map_cfg.name)
                    },
                );
            }
        }

        if server_ac_on {
            stop_autoclick_for_nuker_return(bot, manager, runner, session_id, Some(true)).await;
        }
    }

    let final_cur = initial_cur.saturating_add(mined_this_run).min(target_eff);
    manager.log_acc(
        &acc.id,
        &acc.username,
        if final_cur >= target_eff { "success" } else { "system" },
        format!(
            "🏰 Guild Đào block [{quest_title}]: đã đào +{mined_this_run} block (ước tính {final_cur}/{target_eff}) — quay về NPC Guild xác nhận tiến độ!"
        ),
    );
    (mined_this_run as usize, false)
}

async fn run_guild_task_flow(
    bot: Client,
    manager: Arc<BotManager>,
    runner: Arc<AccountRunner>,
    session_id: u64,
    auto_execute: bool,
    scope: String,
) {
    let Some(acc) = manager.get_account(&runner.account_id) else {
        return;
    };

    {
        let mut rt = runner.inner.lock();
        if runner.is_shutting_down() || !bot.logged_in() || rt.session_id != session_id {
            return;
        }
        rt.dang_thuc_thi_vao_dao = true;
        rt.waiting_for_warp_menu = false;
        rt.manual_idle = false;
        rt.phase = "guild_task".to_string();
    }
    stop_pathfinding_clean(&bot).await;
    manager.emit_state();

    let finish = |phase: &str, set_idle: bool, stop_msg: &str| {
        {
            let mut rt = runner.inner.lock();
            if rt.session_id == session_id {
                rt.dang_thuc_thi_vao_dao = false;
                rt.active_task_handle = None;
                rt.phase = phase.to_string();
                if set_idle {
                    rt.manual_idle = true;
                }
            }
        }
        if auto_execute {
            if let Some(st) = manager.guild_active.lock().get_mut(&acc.id) {
                st.running = false;
                st.state = "stopped".to_string();
                st.next_check_secs = 0;
                st.status_text = stop_msg.to_string();
                st.updated_at = Local::now().format("%H:%M:%S").to_string();
            }
        }
        manager.emit_state();
    };

    let scope_label = match scope.as_str() {
        "shared" => "Nhiệm vụ chung Guild",
        "server" => "Nhiệm vụ Server",
        _ => "Nhiệm vụ cá nhân",
    };

    // Per-quest stall cooldown (35s) with exact human-readable reason so an account that cannot
    // complete a quest NEVER claims "Đã làm xong" and retries promptly once gear/XP/money is ready!
    let mut stalled_cooldowns: HashMap<(usize, String), (Instant, String)> = HashMap::new();
    let mut cycle: u64 = 0;

    loop {
        if !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled() {
            finish("online", true, "Đã dừng nhiệm vụ Guild.");
            return;
        }

        let tasks = manager.get_settings().tasks;
        cycle = cycle.saturating_add(1);

        if auto_execute {
            set_guild_active_status(
                &manager,
                &acc.id,
                &acc.username,
                &scope,
                if cycle == 1 { "scanning" } else { "returning_npc" },
                None,
                None,
                0,
                0,
                if cycle == 1 {
                    format!("Đang đi tới NPC Guild để quét ({scope_label})...")
                } else {
                    format!("Đang quay về NPC Guild kiểm tra & nhận nhiệm vụ mới ({scope_label})...")
                },
                0,
            );
        }

        let already_at_guild = bot.position().distance_to(tasks.guild_pos.to_vec3()) <= 2.8;
        if already_at_guild {
            if cycle == 1 || !auto_execute {
                manager.log_acc(
                    &acc.id,
                    &acc.username,
                    "system",
                    "Guild: đã đứng đúng tọa độ NPC Guild — tương tác trực tiếp!",
                );
            }
        } else {
            if !return_to_sanh_via_spawn(
                &bot,
                &manager,
                &runner,
                session_id,
                &acc.id,
                &acc.username,
                "Guild",
            )
            .await
            {
                let in_map1 =
                    ensure_in_map1_area(&bot, &manager, &runner, session_id, tasks.guild_pos).await;
                if !in_map1 {
                    if !auto_execute {
                        finish("online", true, "Không thể về Map 1 để quét Guild.");
                        return;
                    }
                    set_guild_active_status(
                        &manager,
                        &acc.id,
                        &acc.username,
                        &scope,
                        "waiting_refresh",
                        None,
                        None,
                        0,
                        0,
                        "Không về được NPC Guild — tự động thử lại sau 15 giây...",
                        15,
                    );
                    for rem in (1..=15u64).rev() {
                        sleep(Duration::from_secs(1)).await;
                        if !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled() {
                            finish("online", true, "Đã dừng nhiệm vụ Guild.");
                            return;
                        }
                        if rem % 3 == 0 {
                            if let Some(st) = manager.guild_active.lock().get_mut(&acc.id) {
                                st.next_check_secs = rem;
                            }
                            manager.emit_state();
                        }
                    }
                    continue;
                }
            }

            let start_dist = bot.position().distance_to(tasks.guild_pos.to_vec3());
            manager.log_acc(
                &acc.id,
                &acc.username,
                "system",
                format!(
                    "Guild: cách NPC {:.1}m — đang di chuyển tới ({}, {}, {}) bằng Azalea...",
                    start_dist, tasks.guild_pos.x, tasks.guild_pos.y, tasks.guild_pos.z
                ),
            );
            let opts = PathfinderOpts::new().allow_mining(false);
            let _ = goto_with_sprint(
                &bot,
                BlockPosGoal(tasks.guild_pos.to_block_pos()),
                opts,
                Duration::from_secs(50),
            )
            .await;
            bot.stop_pathfinding();
            disable_sprint(&bot);
        }

        if !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled() {
            finish("online", true, "Đã dừng nhiệm vụ Guild.");
            return;
        }

        let _ = bot.set_direction(tasks.guild_yaw, tasks.guild_pitch);
        sleep(Duration::from_millis(380)).await;

        let mut handle_opt = interact_nearest_npc_in_direction(&bot, tasks.guild_yaw).await;
        if handle_opt.is_none()
            && runner.is_session_valid(&bot, session_id)
            && !runner.is_task_cancelled()
        {
            sleep(Duration::from_millis(600)).await;
            let _ = bot.set_direction(tasks.guild_yaw, tasks.guild_pitch);
            sleep(Duration::from_millis(250)).await;
            handle_opt = interact_nearest_npc_in_direction(&bot, tasks.guild_yaw).await;
        }

        let scan = if let Some(handle) = handle_opt {
            sleep(Duration::from_millis(450)).await;
            let title = bot
                .get_component::<Inventory>()
                .and_then(|inv| inv.container_menu_title)
                .map(|t| strip_mc_colors(&t.to_string()))
                .unwrap_or_else(|| "GUILD MISSIONS".to_string());
            let contents = handle.contents().unwrap_or_default();
            let cd_secs = runner
                .inner
                .lock()
                .last_guild_reroll_at
                .map(|t| 900u64.saturating_sub(t.elapsed().as_secs()))
                .unwrap_or(0);

            let mut parsed =
                parse_guild_gui(&acc.id, &acc.username, title.clone(), &contents, cd_secs);
            manager.guild_scans.lock().insert(acc.id.clone(), parsed.clone());
            manager.emit_state();

            if cycle == 1 || !auto_execute {
                manager.log_acc(
                    &acc.id,
                    &acc.username,
                    "success",
                    format!(
                        "Guild: đã quét xong bảng [{}] ({} nhiệm vụ cá nhân, chung: {}, server: {}).",
                        parsed.title,
                        parsed.personal.len(),
                        parsed.shared.as_ref().map(|m| m.title.as_str()).unwrap_or("—"),
                        parsed.server.as_ref().map(|m| m.title.as_str()).unwrap_or("—")
                    ),
                );
            }

            // Auto skip/reroll kill-mob quests strictly for the chosen scope while GUI is open
            if auto_execute {
                if scope == "shared"
                    && let Some((slot0, slot1, mtitle, mkind)) = parsed
                        .shared
                        .as_ref()
                        .filter(|m| {
                            !m.completed
                                && ((tasks.guild_reroll_kill_mob && m.task_kind == "kill_mob")
                                    || (tasks.guild_reroll_mine && m.task_kind == "mine"))
                        })
                        .map(|m| (m.slot_0based, m.slot_1based, m.title.clone(), m.task_kind.clone()))
                {
                    let kind_vn = if mkind == "mine" { "đào block" } else { "đánh quái" };
                    handle.shift_click(slot0);
                    manager.log_acc(
                        &acc.id,
                        &acc.username,
                        "system",
                        format!(
                            "Guild: nhiệm vụ chung [{mtitle}] (ô {slot1}) là {kind_vn} — đã Shift-click vote bỏ qua!"
                        ),
                    );
                    sleep(Duration::from_millis(700)).await;
                    if let Some(updated_contents) = handle.contents() {
                        let rem_cd = runner
                            .inner
                            .lock()
                            .last_guild_reroll_at
                            .map(|t| 900u64.saturating_sub(t.elapsed().as_secs()))
                            .unwrap_or(0);
                        parsed = parse_guild_gui(
                            &acc.id,
                            &acc.username,
                            title.clone(),
                            &updated_contents,
                            rem_cd,
                        );
                        manager.guild_scans.lock().insert(acc.id.clone(), parsed.clone());
                        manager.emit_state();
                    }
                }

                if scope == "personal" && (tasks.guild_reroll_kill_mob || tasks.guild_reroll_mine) {
                    let reroll_target = parsed
                        .personal
                        .iter()
                        .find(|m| {
                            !m.completed
                                && ((tasks.guild_reroll_kill_mob && m.task_kind == "kill_mob")
                                    || (tasks.guild_reroll_mine && m.task_kind == "mine"))
                        })
                        .map(|m| (m.slot_0based, m.slot_1based, m.title.clone(), m.task_kind.clone()));

                    if let Some((slot0, slot1, mtitle, mkind)) = reroll_target {
                        let kind_vn = if mkind == "mine" { "đào block" } else { "đánh quái" };
                        let can_reroll = runner
                            .inner
                            .lock()
                            .last_guild_reroll_at
                            .is_none_or(|t| t.elapsed() >= Duration::from_secs(900));
                        if can_reroll {
                            handle.right_click(slot0);
                            runner.inner.lock().last_guild_reroll_at = Some(Instant::now());
                            manager.log_acc(
                                &acc.id,
                                &acc.username,
                                "system",
                                format!(
                                    "Guild: nhiệm vụ [{mtitle}] (ô {slot1}) là {kind_vn} — đã chuột phải đổi nhiệm vụ!"
                                ),
                            );
                            sleep(Duration::from_millis(900)).await;
                            if let Some(updated_contents) = handle.contents() {
                                parsed = parse_guild_gui(
                                    &acc.id,
                                    &acc.username,
                                    title,
                                    &updated_contents,
                                    900,
                                );
                                manager.guild_scans.lock().insert(acc.id.clone(), parsed.clone());
                                manager.emit_state();
                                if let Some(after_m) =
                                    parsed.personal.iter().find(|m| m.slot_0based == slot0)
                                {
                                    let still_skipped = after_m.task_kind == "kill_mob"
                                        || (tasks.guild_reroll_mine && after_m.task_kind == "mine");
                                    if still_skipped {
                                        let after_vn = if after_m.task_kind == "mine" {
                                            "đào block"
                                        } else {
                                            "đánh quái"
                                        };
                                        manager.log_acc(
                                            &acc.id,
                                            &acc.username,
                                            "warn",
                                            format!(
                                                "⏭ Guild: sau khi đổi vẫn là nhiệm vụ {after_vn} [{}] — tự động bỏ qua, làm các nhiệm vụ còn lại!",
                                                after_m.title
                                            ),
                                        );
                                    } else {
                                        manager.log_acc(
                                            &acc.id,
                                            &acc.username,
                                            "success",
                                            format!(
                                                "✅ Guild: đã đổi nhiệm vụ {kind_vn} sang [{}]!",
                                                after_m.title
                                            ),
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }

            handle.close();
            sleep(Duration::from_millis(320)).await;
            parsed
        } else if !auto_execute {
            manager.log_acc(
                &acc.id,
                &acc.username,
                "warn",
                "Guild: không tìm thấy hoặc không mở được giao diện NPC Guild.",
            );
            finish("online", true, "Không mở được NPC Guild.");
            return;
        } else {
            manager.log_acc(
                &acc.id,
                &acc.username,
                "warn",
                "Guild: tạm chưa mở được NPC Guild — sẽ tự động kiểm tra lại sau 12 giây...",
            );
            set_guild_active_status(
                &manager,
                &acc.id,
                &acc.username,
                &scope,
                "waiting_refresh",
                None,
                None,
                0,
                0,
                "Chưa mở được NPC Guild — tự động thử lại sau 12 giây...",
                12,
            );
            for rem in (1..=12u64).rev() {
                sleep(Duration::from_secs(1)).await;
                if !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled() {
                    finish("online", true, "Đã dừng nhiệm vụ Guild.");
                    return;
                }
                if rem % 2 == 0 {
                    if let Some(st) = manager.guild_active.lock().get_mut(&acc.id) {
                        st.next_check_secs = rem;
                    }
                    manager.emit_state();
                }
            }
            continue;
        };

        // One-shot scan button stops right after scanning!
        if !auto_execute {
            finish("online", true, "Đã quét bảng Guild.");
            return;
        }

        if !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled() {
            finish("online", true, "Đã dừng nhiệm vụ Guild.");
            return;
        }

        // Sync completed quests from fresh NPC scan & drop stall entries for refreshed quests
        sync_guild_completed_from_scan(&manager, &acc.id, &scan, &scope);

        let scoped_missions: Vec<GuildMissionDto> = match scope.as_str() {
            "shared" => scan.shared.clone().into_iter().collect(),
            "server" => scan.server.clone().into_iter().collect(),
            _ => scan.personal.clone(),
        };

        stalled_cooldowns.retain(|(slot_k, title_k), (since, _)| {
            since.elapsed() < Duration::from_secs(35)
                && scoped_missions
                    .iter()
                    .any(|m| m.slot_0based == *slot_k && m.title == *title_k && !m.completed)
        });
        {
            let mut active_map = manager.guild_active.lock();
            if let Some(st) = active_map.get_mut(&acc.id) {
                st.stalled_quests = stalled_cooldowns
                    .iter()
                    .map(|((_, title), (_, reason))| format!("{title}: {reason}"))
                    .collect();
            }
        }

        // Priority: Reforge (#1) -> Enchant (#2) -> Mine (#3); Online counts passively while waiting at NPC Guild
        let priority_rank = |kind: &str| -> u8 {
            match kind {
                "reforge" => 0,
                "enchant" => 1,
                "mine" => 2,
                "online" => 3,
                _ => 4,
            }
        };

        let mut executable: Vec<GuildMissionDto> = scoped_missions
            .iter()
            .filter(|m| {
                if m.completed || stalled_cooldowns.contains_key(&(m.slot_0based, m.title.clone())) {
                    return false;
                }
                match m.task_kind.as_str() {
                    "reforge" | "enchant" => true,
                    "mine" => !tasks.guild_reroll_mine,
                    _ => false,
                }
            })
            .cloned()
            .collect();
        executable.sort_by_key(|m| priority_rank(&m.task_kind));

        if let Some(task) = executable.into_iter().next() {
            let (cur_p, tgt_p) = if task.progress_target > 0 {
                (task.progress_current, task.progress_target)
            } else {
                let (c, t) = parse_guild_quest_progress(&task.title, &task.lore);
                if t > 0 {
                    (c, t)
                } else {
                    (0, parse_guild_quest_remaining(&task).unwrap_or(15))
                }
            };

            let (_, stall_reason) = match task.task_kind.as_str() {
                "reforge" => {
                    run_guild_reforge_quest(
                        &bot,
                        &manager,
                        &runner,
                        session_id,
                        &tasks,
                        &acc,
                        &scope,
                        task.slot_0based,
                        &task.title,
                        cur_p,
                        tgt_p,
                    )
                    .await
                }
                "enchant" => {
                    run_guild_enchant_quest(
                        &bot,
                        &manager,
                        &runner,
                        session_id,
                        &tasks,
                        &acc,
                        &scope,
                        task.slot_0based,
                        &task.title,
                        cur_p,
                        tgt_p,
                    )
                    .await
                }
                "mine" => {
                    let (mined, failed) = run_guild_mine_quest(
                        &bot,
                        &manager,
                        &runner,
                        session_id,
                        &acc,
                        &scope,
                        task.slot_0based,
                        &task.title,
                        cur_p,
                        tgt_p,
                    )
                    .await;
                    (
                        mined,
                        if failed {
                            Some("Không thể tới map đào để làm nhiệm vụ".to_string())
                        } else {
                            None
                        },
                    )
                }
                _ => (0, None),
            };

            if let Some(reason) = stall_reason {
                stalled_cooldowns.insert(
                    (task.slot_0based, task.title.clone()),
                    (Instant::now(), reason),
                );
                let mut active_map = manager.guild_active.lock();
                if let Some(st) = active_map.get_mut(&acc.id) {
                    st.stalled_quests = stalled_cooldowns
                        .iter()
                        .map(|((_, title), (_, r))| format!("{title}: {r}"))
                        .collect();
                }
            }

            // Immediately loop back to NPC Guild to verify completion and start next/refreshed quest!
            continue;
        }

        // Distinguish cleanly between:
        // 1) `stalled`: this account STILL has unfinished executable quests that hit an issue (NEVER claim "Đã làm xong"!)
        // 2) `waiting_refresh`: this account genuinely finished ALL executable quests in its scope -> wait at NPC for refresh!
        let all_done = !scoped_missions.is_empty() && scoped_missions.iter().all(|m| m.completed);
        let has_stalled = !stalled_cooldowns.is_empty();
        let (wait_state, wait_secs, wait_msg) = if has_stalled {
            let pending_titles: Vec<String> = stalled_cooldowns
                .keys()
                .map(|(_, t)| t.clone())
                .collect();
            let first_reason = stalled_cooldowns
                .values()
                .next()
                .map(|(_, r)| r.as_str())
                .unwrap_or("Không thể thực hiện nhiệm vụ");
            (
                "stalled",
                35u64,
                format!(
                    "⚠️ Chưa xong [{}]: {} — tự động thử lại sau 35s...",
                    pending_titles.join(", "),
                    first_reason
                ),
            )
        } else if all_done {
            (
                "waiting_refresh",
                25u64,
                format!(
                    "✅ Đã làm xong toàn bộ {scope_label} — đang đứng tại NPC Guild đợi nhiệm vụ làm mới..."
                ),
            )
        } else {
            (
                "waiting_refresh",
                25u64,
                format!(
                    "⏳ Đã làm xong các nhiệm vụ tự làm ({scope_label}) — đang đứng tại NPC Guild đợi nhiệm vụ làm mới..."
                ),
            )
        };

        set_guild_active_status(
            &manager,
            &acc.id,
            &acc.username,
            &scope,
            wait_state,
            None,
            None,
            0,
            0,
            wait_msg.clone(),
            wait_secs,
        );
        if cycle == 1 || has_stalled || cycle % 4 == 0 {
            manager.log_acc(
                &acc.id,
                &acc.username,
                if has_stalled { "warn" } else { "system" },
                format!("🏰 {wait_msg}"),
            );
        }

        for rem in (1..=wait_secs).rev() {
            sleep(Duration::from_secs(1)).await;
            if !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled() {
                finish("online", true, "Đã dừng nhiệm vụ Guild.");
                return;
            }
            if rem % 2 == 0 || rem == 1 {
                if let Some(st) = manager.guild_active.lock().get_mut(&acc.id) {
                    st.next_check_secs = rem;
                }
                manager.emit_state();
            }
        }
    }
}

async fn navigate_to_enchant_stand(
    bot: &Client,
    manager: &Arc<BotManager>,
    runner: &Arc<AccountRunner>,
    session_id: u64,
    tasks: &TaskSettings,
    acc_id: &str,
    username: &str,
) -> bool {
    let target_vec = tasks.enchant_stand_pos.to_vec3();
    let already_at_table = bot.position().distance_to(target_vec) <= 3.5;

    if already_at_table {
        manager.log_acc(
            acc_id,
            username,
            "system",
            "Enchant: đã đứng đúng tọa độ bàn Enchant — mở trực tiếp không cần warp lại!",
        );
    } else {
        if !ensure_in_map1_area(bot, manager, runner, session_id, tasks.enchant_stand_pos).await {
            return false;
        }
        // Guarantee no StopPathfindingEvent is queued in the same ECS tick
        sleep(Duration::from_millis(160)).await;
        if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
            return false;
        }

        let start_pos_info = {
            let p = bot.position();
            format!(
                "({:.1}, {:.1}, {:.1}) — cách {:.1}m",
                p.x,
                p.y,
                p.z,
                p.distance_to(target_vec)
            )
        };
        manager.log_acc(
            acc_id,
            username,
            "system",
            format!(
                "Enchant: đang ở {start_pos_info}, di chuyển tới ({}, {}, {}) bằng Azalea...",
                tasks.enchant_stand_pos.x, tasks.enchant_stand_pos.y, tasks.enchant_stand_pos.z
            ),
        );

        let opts = PathfinderOpts::new().allow_mining(false);
        let _ = goto_with_sprint(
            bot,
            BlockPosGoal(tasks.enchant_stand_pos.to_block_pos()),
            opts.clone(),
            Duration::from_secs(60),
        )
        .await;

        if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
            bot.force_stop_pathfinding();
            disable_sprint(bot);
            return false;
        }

        // If partial-chunk pathfinding stopped early, retry once with RadiusGoal(2.0)
        let rem_dist = bot.position().distance_to(target_vec);
        if rem_dist > 4.0 {
            stop_pathfinding_clean(bot).await;
            manager.log_acc(
                acc_id,
                username,
                "system",
                format!(
                    "Enchant: còn cách bàn Enchant {rem_dist:.1}m — tiếp tục tiến tới ({}, {}, {})...",
                    tasks.enchant_stand_pos.x, tasks.enchant_stand_pos.y, tasks.enchant_stand_pos.z
                ),
            );
            let _ = goto_with_sprint(bot, RadiusGoal::new(target_vec, 2.0), opts, Duration::from_secs(45)).await;
        }
        bot.stop_pathfinding();
        disable_sprint(bot);
    }

    if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
        return false;
    }

    let _ = bot.set_direction(tasks.enchant_yaw, tasks.enchant_pitch);
    sleep(Duration::from_millis(350)).await;
    true
}

async fn open_enchant_table(
    bot: &Client,
    manager: &Arc<BotManager>,
    runner: &Arc<AccountRunner>,
    session_id: u64,
    tasks: &TaskSettings,
    acc_id: &str,
    username: &str,
) -> Option<azalea::container::ContainerHandle> {
    if !navigate_to_enchant_stand(bot, manager, runner, session_id, tasks, acc_id, username).await {
        return None;
    }

    let table_block = tasks.enchant_table_pos.to_block_pos();
    manager.log_acc(
        acc_id,
        username,
        "system",
        format!(
            "Enchant: xoay hướng Đông ({:.1} / {:.1}) và chuột phải bàn Enchant ({}, {}, {})...",
            tasks.enchant_yaw, tasks.enchant_pitch, table_block.x, table_block.y, table_block.z
        ),
    );

    let h = bot.get_inventory();
    if h.id() != 0 {
        h.close();
        sleep(Duration::from_millis(250)).await;
    }

    bot.open_container_at_with_timeout_ticks(table_block, Some(80))
        .await
}

async fn open_enchant_table_raw(
    bot: &Client,
    manager: &Arc<BotManager>,
    runner: &Arc<AccountRunner>,
    session_id: u64,
    tasks: &TaskSettings,
    acc_id: &str,
    username: &str,
) -> Option<i32> {
    if !navigate_to_enchant_stand(bot, manager, runner, session_id, tasks, acc_id, username).await {
        return None;
    }

    let table_block = tasks.enchant_table_pos.to_block_pos();
    manager.log_acc(
        acc_id,
        username,
        "system",
        format!(
            "Enchant: xoay hướng Đông ({:.1} / {:.1}) và chuột phải bàn Enchant ({}, {}, {})...",
            tasks.enchant_yaw, tasks.enchant_pitch, table_block.x, table_block.y, table_block.z
        ),
    );

    let h = bot.get_inventory();
    if h.id() != 0 {
        h.close();
        sleep(Duration::from_millis(250)).await;
    }

    bot.ecs
        .lock()
        .entity_mut(bot.entity)
        .insert(WaitingForInventoryOpen);
    bot.block_interact(table_block);

    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        sleep(Duration::from_millis(100)).await;
        if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
            return None;
        }
        let still_waiting = bot
            .ecs
            .lock()
            .get::<WaitingForInventoryOpen>(bot.entity)
            .is_some();
        if let Some(inv) = bot.get_component::<Inventory>()
            && !still_waiting
            && inv.id != 0
            && inv.container_menu.is_some()
        {
            return Some(inv.id);
        }
    }
    None
}

async fn run_enchant_scan_flow(
    bot: Client,
    manager: Arc<BotManager>,
    runner: Arc<AccountRunner>,
    session_id: u64,
) {
    let Some(acc) = manager.get_account(&runner.account_id) else {
        return;
    };
    let tasks = manager.get_settings().tasks;

    {
        let mut rt = runner.inner.lock();
        if runner.is_shutting_down() || !bot.logged_in() || rt.session_id != session_id {
            return;
        }
        rt.dang_thuc_thi_vao_dao = true;
        rt.waiting_for_warp_menu = false;
        rt.phase = "enchanting".to_string();
    }
    stop_pathfinding_clean(&bot).await;
    manager.emit_state();

    let finish = || {
        let mut rt = runner.inner.lock();
        if rt.session_id == session_id {
            rt.dang_thuc_thi_vao_dao = false;
            rt.active_task_handle = None;
            rt.phase = "online".to_string();
        }
        drop(rt);
        manager.emit_state();
    };

    if bot.position().distance_to(tasks.enchant_stand_pos.to_vec3()) > 4.0 {
        let _ = return_to_sanh_via_spawn(
            &bot,
            &manager,
            &runner,
            session_id,
            &acc.id,
            &acc.username,
            "Enchant",
        )
        .await;
        if !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled() {
            finish();
            return;
        }
    }

    let Some(table_win_id) =
        open_enchant_table_raw(&bot, &manager, &runner, session_id, &tasks, &acc.id, &acc.username)
            .await
    else {
        manager.log_acc(
            &acc.id,
            &acc.username,
            "warn",
            "Enchant: không mở được bàn Enchant tại (109.6, 200.7, 57.6).",
        );
        finish();
        return;
    };

    sleep(Duration::from_millis(450)).await;
    let table_ref = bot.get_inventory();
    let table_contents = table_ref.contents().unwrap_or_default();
    let table_dtos: Vec<Option<InventoryItemDto>> = table_contents
        .iter()
        .enumerate()
        .map(|(i, s)| item_stack_to_dto(i, s))
        .collect();
    manager
        .enchant_table_scans
        .lock()
        .insert(acc.id.clone(), table_dtos);
    manager.emit_state();

    // Click 1-based slot 5 = 0-based slot 4 to open "Danh Sách Enchant" (9x6)
    manager.log_acc(
        &acc.id,
        &acc.username,
        "system",
        "Enchant: đã quét bảng 9×5 — bấm ô thứ 5 (index 4) mở Danh Sách Enchant...",
    );
    bot.ecs
        .lock()
        .entity_mut(bot.entity)
        .insert(WaitingForInventoryOpen);
    table_ref.left_click(4usize);

    // Wait for the new 9x6 panel (Danh Sách Enchant) without dropping a ContainerHandle!
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut list_opened = false;
    while Instant::now() < deadline {
        sleep(Duration::from_millis(100)).await;
        if !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled() {
            break;
        }
        let still_waiting = bot
            .ecs
            .lock()
            .get::<WaitingForInventoryOpen>(bot.entity)
            .is_some();
        if let Some(inv) = bot.get_component::<Inventory>()
            && inv.id != 0
            && inv.container_menu.is_some()
        {
            let slots_len = inv
                .container_menu
                .as_ref()
                .map(|m| m.contents().len())
                .unwrap_or(0);
            if (!still_waiting && inv.id != table_win_id) || (!still_waiting && slots_len == 54) {
                list_opened = true;
                break;
            }
        }
    }

    sleep(Duration::from_millis(450)).await;

    let list_contents = bot
        .get_inventory()
        .contents()
        .unwrap_or_default();

    // 9x6 Danh Sách Enchant: 1-based slots 11..=17 (0-based 10..=16) and 20..=24 (0-based 19..=23)
    // Plus fallback check across 10..=43 for any extra enchanted books
    let target_slots: Vec<usize> = (10..=16)
        .chain(19..=23)
        .chain(24..=43)
        .collect();

    let mut books: Vec<EnchantBookDto> = Vec::new();
    let mut seen_slots = HashSet::new();
    for slot_idx in target_slots {
        if !seen_slots.insert(slot_idx) {
            continue;
        }
        let Some(stack) = list_contents.get(slot_idx) else {
            continue;
        };
        if stack.is_empty() {
            continue;
        }
        let item_id = kind_path(stack.kind());
        // Skip border glass panes and barrier; accept enchanted_book / book / written_book (or any non-glass item in 10..=16 and 19..=23)
        let in_primary_range = (10..=16).contains(&slot_idx) || (19..=23).contains(&slot_idx);
        let is_border_or_close = item_id.ends_with("stained_glass_pane")
            || item_id == "glass_pane"
            || item_id == "barrier";
        if is_border_or_close {
            continue;
        }
        if !in_primary_range
            && item_id != "enchanted_book"
            && item_id != "book"
            && item_id != "written_book"
        {
            continue;
        }

        let name = stack
            .get_component::<CustomName>()
            .map(|c| strip_mc_colors(&c.name.to_string()))
            .or_else(|| {
                stack
                    .get_component::<ItemName>()
                    .map(|c| strip_mc_colors(&c.name.to_string()))
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("Enchant #{}", slot_idx + 1));
        let properties: Vec<String> = stack
            .get_component::<Lore>()
            .map(|l| {
                l.lines
                    .iter()
                    .map(|line| strip_mc_colors(&line.to_string()))
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        books.push(EnchantBookDto {
            slot: slot_idx + 1, // 1-based slot (11..=17, 20..=24)
            name,
            item_id,
            properties,
        });
    }

    let h = bot.get_inventory();
    if h.id() != 0 {
        h.close();
    }

    if !books.is_empty() {
        let count = books.len();
        let preview_names: Vec<String> = books.iter().map(|b| b.name.clone()).collect();
        {
            let mut store = manager.store.lock();
            store.enchant_catalog = books;
            let _ = store.save();
        }
        manager.log_acc(
            &acc.id,
            &acc.username,
            "success",
            format!(
                "Enchant: đã quét và lưu vĩnh viễn {count} dòng Enchant (ô 11–17, 20–24): {}",
                preview_names.join(", ")
            ),
        );
    } else {
        manager.log_acc(
            &acc.id,
            &acc.username,
            "warn",
            format!(
                "Enchant: chưa đọc được sách nào từ Danh Sách Enchant (mở bảng mới: {list_opened}, số ô: {}).",
                list_contents.len()
            ),
        );
    }

    finish();
}

fn to_roman_level(lv: u32) -> String {
    match lv {
        1 => "I".to_string(),
        2 => "II".to_string(),
        3 => "III".to_string(),
        4 => "IV".to_string(),
        5 => "V".to_string(),
        6 => "VI".to_string(),
        7 => "VII".to_string(),
        8 => "VIII".to_string(),
        9 => "IX".to_string(),
        10 => "X".to_string(),
        11 => "XI".to_string(),
        12 => "XII".to_string(),
        13 => "XIII".to_string(),
        14 => "XIV".to_string(),
        15 => "XV".to_string(),
        16 => "XVI".to_string(),
        17 => "XVII".to_string(),
        18 => "XVIII".to_string(),
        19 => "XIX".to_string(),
        20 => "XX".to_string(),
        n => n.to_string(),
    }
}

fn parse_roman_or_int(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.contains('%')
        || trimmed.contains('+')
        || trimmed.contains('$')
    {
        return None;
    }
    // Support formats like "III/V" or "3/5" -> take the current level on the left of '/'
    let left_part = trimmed.split('/').next().unwrap_or(trimmed);
    if left_part.contains('.') {
        return None;
    }
    let cleaned = left_part
        .trim_matches(|c: char| !c.is_ascii_alphanumeric())
        .to_uppercase();
    if cleaned.is_empty() {
        return None;
    }
    if let Ok(n) = cleaned.parse::<u32>()
        && (1..=30).contains(&n)
    {
        return Some(n);
    }
    match cleaned.as_str() {
        "I" => Some(1),
        "II" => Some(2),
        "III" => Some(3),
        "IV" => Some(4),
        "V" => Some(5),
        "VI" => Some(6),
        "VII" => Some(7),
        "VIII" => Some(8),
        "IX" => Some(9),
        "X" => Some(10),
        "XI" => Some(11),
        "XII" => Some(12),
        "XIII" => Some(13),
        "XIV" => Some(14),
        "XV" => Some(15),
        "XVI" => Some(16),
        "XVII" => Some(17),
        "XVIII" => Some(18),
        "XIX" => Some(19),
        "XX" => Some(20),
        _ => None,
    }
}

fn parse_enchant_target(raw: &str) -> (String, Vec<u32>) {
    let trimmed = raw.trim();
    if let Some((name_part, lvl_part)) = trimmed.rsplit_once('|') {
        let base = name_part
            .trim()
            .to_lowercase()
            .trim_end_matches(" enchant")
            .trim()
            .to_string();
        let mut levels: Vec<u32> = Vec::new();
        for tok in lvl_part.split([',', ';', '/']) {
            let t = tok.trim();
            if t.is_empty()
                || t == "0"
                || t.eq_ignore_ascii_case("any")
                || t.eq_ignore_ascii_case("bất kỳ")
                || t.eq_ignore_ascii_case("bat ky")
            {
                return (base, Vec::new());
            }
            if let Some(lv) = parse_roman_or_int(t)
                && !levels.contains(&lv)
            {
                levels.push(lv);
            }
        }
        levels.sort_unstable();
        return (base, levels);
    }

    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    if tokens.len() >= 2
        && let Some(lvl) = parse_roman_or_int(tokens[tokens.len() - 1])
    {
        let base = tokens[..tokens.len() - 1]
            .join(" ")
            .to_lowercase()
            .trim_end_matches(" enchant")
            .trim()
            .to_string();
        if !base.is_empty() {
            return (base, vec![lvl]);
        }
    }

    let base = trimmed
        .to_lowercase()
        .trim_end_matches(" enchant")
        .trim_end_matches(" reforge")
        .trim()
        .to_string();
    (base, Vec::new())
}

fn pretty_enchant_target_base(raw: &str) -> String {
    let trimmed = raw.trim();
    let name_part = if let Some((before_pipe, _)) = trimmed.rsplit_once('|') {
        before_pipe.trim().to_string()
    } else {
        let tokens: Vec<&str> = trimmed.split_whitespace().collect();
        if tokens.len() >= 2 && parse_roman_or_int(tokens[tokens.len() - 1]).is_some() {
            tokens[..tokens.len() - 1].join(" ")
        } else {
            trimmed.to_string()
        }
    };
    name_part
        .trim()
        .strip_suffix(" Enchant")
        .or_else(|| name_part.trim().strip_suffix(" enchant"))
        .unwrap_or(name_part.trim())
        .trim()
        .to_string()
}

/// Strictly checks whether a single Lore line contains an enchant entry matching `base_name`
/// and one of `req_levels` (or any level when `req_levels` is empty). Returns `Some(detected_level)` on match.
fn line_matches_enchant(
    line_lc: &str,
    base_name: &str,
    req_levels: &[u32],
) -> Option<Option<u32>> {
    if base_name.is_empty() {
        return None;
    }
    // Split multi-column enchant lines (e.g. "Sharpness V • Efficiency IV" or "A III, B II")
    for seg in line_lc.split(|c: char| matches!(c, '•' | '|' | ',')) {
        let cleaned_seg = seg.trim_start_matches(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    '-' | '*' | '+' | '▸' | '►' | '»' | '★' | '✦' | '❖' | '◆' | '▪' | '▫' | '>' | ':'
                )
        });
        if cleaned_seg.len() < base_name.len() || !cleaned_seg.starts_with(base_name) {
            continue;
        }
        let rest = &cleaned_seg[base_name.len()..];
        if let Some(next_ch) = rest.chars().next()
            && next_ch.is_ascii_alphanumeric()
        {
            continue;
        }

        // Extract the immediate level token right after the enchant name (ignoring filler labels like "Lv.", "Cấp", ":")
        let mut found_lvl: Option<u32> = None;
        let mut tokens = rest.split_whitespace();
        if let Some(first_tok) = tokens.next() {
            let t0 = first_tok.trim_matches(|c: char| matches!(c, ':' | '-' | '[' | '(' | ']' | ')'));
            let t0_stripped = t0
                .strip_prefix("lv.")
                .or_else(|| t0.strip_prefix("lvl."))
                .or_else(|| t0.strip_prefix("lv"))
                .or_else(|| t0.strip_prefix("level"))
                .unwrap_or(t0);
            if matches!(t0, "" | "lv" | "lvl" | "level" | "cap" | "cấp" | "tier") {
                if let Some(second_tok) = tokens.next() {
                    found_lvl = parse_roman_or_int(second_tok);
                }
            } else {
                found_lvl = parse_roman_or_int(t0_stripped);
            }
        }

        if req_levels.is_empty() {
            return Some(found_lvl);
        }
        if let Some(lv) = found_lvl
            && req_levels.contains(&lv)
        {
            return Some(Some(lv));
        }
    }
    None
}

/// Checks whether `stack` strictly satisfies the user's selected Enchant targets & levels.
/// Returns `Some(Vec<matched_display_labels>)` when matched, or `None` otherwise.
fn find_matched_enchants(
    stack: &ItemStack,
    targets: &[String],
    match_all: bool,
) -> Option<Vec<String>> {
    if targets.is_empty() || stack.is_empty() {
        return None;
    }
    // Only scan item Lore lines (never CustomName) so item names cannot cause false positives.
    let mut lines_lc: Vec<String> = Vec::new();
    if let Some(lore) = stack.get_component::<Lore>() {
        for line in &lore.lines {
            let plain = normalize_mc_font(&line.to_string()).to_ascii_lowercase();
            let trimmed = plain.trim();
            if !trimmed.is_empty() {
                lines_lc.push(trimmed.to_string());
            }
        }
    }

    let mut matched_labels: Vec<String> = Vec::new();
    for raw in targets {
        let (base, req_levels) = parse_enchant_target(raw);
        let base_norm = normalize_mc_font(&base).to_ascii_lowercase();
        if base_norm.is_empty() {
            if match_all {
                return None;
            }
            continue;
        }
        let hit_lvl = lines_lc
            .iter()
            .find_map(|line| line_matches_enchant(line, &base_norm, &req_levels));
        if let Some(det_lvl) = hit_lvl {
            let pretty_base = pretty_enchant_target_base(raw);
            let fallback_lvl = if req_levels.len() == 1 {
                Some(req_levels[0])
            } else {
                None
            };
            let label = match det_lvl.or(fallback_lvl) {
                Some(lv) => format!("{pretty_base} {}", to_roman_level(lv)),
                None => pretty_base,
            };
            matched_labels.push(label);
            if !match_all {
                return Some(matched_labels);
            }
        } else if match_all {
            return None;
        }
    }

    if matched_labels.is_empty() {
        None
    } else {
        Some(matched_labels)
    }
}

fn item_slot_fingerprint(stack: &ItemStack) -> (String, String) {
    let cn = stack
        .get_component::<CustomName>()
        .map(|c| c.name.to_string())
        .unwrap_or_default();
    let lr = stack
        .get_component::<Lore>()
        .map(|l| {
            l.lines
                .iter()
                .map(|x| x.to_string())
                .collect::<Vec<_>>()
                .join("|")
        })
        .unwrap_or_default();
    (cn, lr)
}

async fn run_enchant_reroll_flow(
    bot: Client,
    manager: Arc<BotManager>,
    runner: Arc<AccountRunner>,
    session_id: u64,
    req: EnchantRunReq,
) {
    let Some(acc) = manager.get_account(&runner.account_id) else {
        return;
    };
    let tasks = manager.get_settings().tasks;

    {
        let mut rt = runner.inner.lock();
        if runner.is_shutting_down() || !bot.logged_in() || rt.session_id != session_id {
            return;
        }
        rt.dang_thuc_thi_vao_dao = true;
        rt.waiting_for_warp_menu = false;
        rt.phase = "enchanting".to_string();
    }
    stop_pathfinding_clean(&bot).await;
    manager.emit_state();

    let finish = || {
        let mut rt = runner.inner.lock();
        if rt.session_id == session_id {
            rt.dang_thuc_thi_vao_dao = false;
            rt.active_task_handle = None;
            rt.phase = "online".to_string();
        }
        drop(rt);
        manager.emit_state();
    };

    if bot.position().distance_to(tasks.enchant_stand_pos.to_vec3()) > 4.0 {
        let _ = return_to_sanh_via_spawn(
            &bot,
            &manager,
            &runner,
            session_id,
            &acc.id,
            &acc.username,
            "Enchant",
        )
        .await;
        if !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled() {
            finish();
            return;
        }
    }

    let wanted_ident =
        match pull_item_from_pv_if_needed(&bot, &runner, session_id, &req.item_source, req.item_slot).await {
            Ok(id) => id,
            Err(err) => {
                manager.log_acc(&acc.id, &acc.username, "error", format!("Enchant: {err}"));
                finish();
                return;
            }
        };

    let Some(handle) =
        open_enchant_table(&bot, &manager, &runner, session_id, &tasks, &acc.id, &acc.username)
            .await
    else {
        manager.log_acc(
            &acc.id,
            &acc.username,
            "warn",
            "Enchant: không mở được bàn Enchant tại (109.6, 200.7, 57.6).",
        );
        finish();
        return;
    };

    sleep(Duration::from_millis(450)).await;
    let all_slots = handle.slots().unwrap_or_default();
    let container_len = all_slots.len().saturating_sub(36);
    let Some(player_slot) = find_player_slot_in_container(
        &all_slots,
        container_len,
        &req.item_source,
        req.item_slot,
        &wanted_ident,
    ) else {
        manager.log_acc(
            &acc.id,
            &acc.username,
            "warn",
            "Enchant: không tìm thấy vật phẩm đã chọn trong túi đồ.",
        );
        handle.close();
        finish();
        return;
    };

    // 1-based slot 23 = 0-based slot 22; 1-based slot 41 = 0-based slot 40
    let item_slot_0 = 22usize;
    let reroll_slot_0 = 40usize;

    manager.log_acc(
        &acc.id,
        &acc.username,
        "system",
        format!(
            "Enchant: đặt vật phẩm [{}] vào ô 23 (index 22) và bắt đầu roll (ô 41 / index 40)...",
            wanted_ident.1.as_deref().unwrap_or(&wanted_ident.0)
        ),
    );

    let single_guild_roll = req.target_enchants.is_empty() && req.max_rolls == Some(1);
    let delay_ms = req.roll_delay_ms.unwrap_or(tasks.enchant_roll_delay_ms).clamp(50, 5000);

    manager.enchant_active.lock().insert(
        acc.id.clone(),
        EnchantActiveStatusDto {
            running: true,
            rolls_done: 0,
            max_rolls: 0,
            target_enchants: req.target_enchants.clone(),
            item_name: wanted_ident.1.clone().or_else(|| Some(wanted_ident.0.clone())),
            item_id: Some(wanted_ident.0.clone()),
            matched: false,
            last_message: Some("Đang đặt vật phẩm vào bàn Enchant...".to_string()),
            matched_detail: None,
        },
    );
    manager.emit_state();

    if !safe_place_item_into_table_slot(&bot, &runner, &handle, player_slot, item_slot_0).await {
        let _ = safe_retrieve_item_from_table(
            &bot,
            &runner,
            &handle,
            item_slot_0,
            Some(player_slot),
            &manager,
            &acc.id,
            &acc.username,
            "Enchant",
        )
        .await;
        sleep(Duration::from_millis(150)).await;
        handle.close();
        if let Some(st) = manager.enchant_active.lock().get_mut(&acc.id) {
            st.running = false;
            st.last_message = Some(
                "Không thể đặt vật phẩm vào bàn Enchant — đã trả lại túi đồ an toàn.".to_string(),
            );
        }
        manager.log_acc(
            &acc.id,
            &acc.username,
            "warn",
            "🛡️ Enchant: không thể đặt vật phẩm vào bàn (vật phẩm không hợp lệ hoặc mạng lag) — đã trả về túi đồ an toàn trước khi đóng bàn.",
        );
        finish();
        return;
    }

    // Immediately snapshot 9x5 table with the item placed in slot 23
    let initial_contents = handle.contents().unwrap_or_default();
    let initial_dtos: Vec<Option<InventoryItemDto>> = initial_contents
        .iter()
        .enumerate()
        .map(|(i, s)| item_stack_to_dto(i, s))
        .collect();
    manager
        .enchant_table_scans
        .lock()
        .insert(acc.id.clone(), initial_dtos);
    if let Some(st) = manager.enchant_active.lock().get_mut(&acc.id) {
        st.last_message = Some("Đang roll Enchant...".to_string());
    }
    manager.emit_state();

    let fallback_ench_item_name = wanted_ident
        .1
        .clone()
        .unwrap_or_else(|| wanted_ident.0.clone());
    let mut matched = false;
    let mut rolls_done = 0usize;
    let mut matched_ench_labels: Vec<String> = Vec::new();

    loop {
        if !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled() {
            break;
        }
        let contents = handle.contents().unwrap_or_default();
        let Some(cur_st) = contents.get(item_slot_0) else {
            break;
        };
        if cur_st.is_empty() {
            break;
        }
        if rolls_done == 0 {
            // Allow user to re-roll past an existing matched Enchant (e.g. lower level selected)
            // when they explicitly click Start Enchant again; after Roll #1, ANY selected level stops immediately.
            if !req.target_enchants.is_empty()
                && let Some(labels) = find_matched_enchants(cur_st, &req.target_enchants, req.match_all)
            {
                manager.log_acc(
                    &acc.id,
                    &acc.username,
                    "system",
                    format!(
                        "Enchant: vật phẩm hiện có [{}] — tiếp tục roll để tìm dòng/cấp mục tiêu mới...",
                        labels.join(", ")
                    ),
                );
            }
        } else if !req.target_enchants.is_empty()
            && let Some(labels) = find_matched_enchants(cur_st, &req.target_enchants, req.match_all)
        {
            matched_ench_labels = labels;
            matched = true;
            break;
        }

        let seq_before = runner.slot22_seq.load(Ordering::SeqCst);
        let before_fp = item_slot_fingerprint(cur_st);
        let click_t0 = Instant::now();

        handle.left_click(reroll_slot_0);
        rolls_done += 1;

        // Lock-step wait for the server's actual SetSlot/SetContent response for slot 22
        // so fast 50ms rolling NEVER pipelines an overlapping click or overwrites a hit.
        let sync_deadline = Instant::now() + Duration::from_millis(1500);
        while Instant::now() < sync_deadline {
            if !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled() {
                break;
            }
            let seq_now = runner.slot22_seq.load(Ordering::SeqCst);
            let fp_changed = if item_slot_0 != 22 {
                handle
                    .contents()
                    .and_then(|c| c.get(item_slot_0).filter(|s| !s.is_empty()).map(item_slot_fingerprint))
                    .is_some_and(|fp| fp != before_fp)
            } else {
                false
            };
            if (item_slot_0 == 22 && seq_now > seq_before) || fp_changed {
                // Brief settle so Azalea ECS finishes committing the updated ItemStack
                sleep(Duration::from_millis(15)).await;
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }

        // Respect configured roll delay floor without rushing ahead of server sync
        let elapsed = click_t0.elapsed();
        if elapsed < Duration::from_millis(delay_ms) {
            sleep(Duration::from_millis(delay_ms) - elapsed).await;
        }

        let mut updated = handle.contents().unwrap_or_default();
        let dtos: Vec<Option<InventoryItemDto>> = updated
            .iter()
            .enumerate()
            .map(|(i, s)| item_stack_to_dto(i, s))
            .collect();
        manager.enchant_table_scans.lock().insert(acc.id.clone(), dtos);

        let mut hit_labels = updated.get(item_slot_0).and_then(|st| {
            if req.target_enchants.is_empty() {
                None
            } else {
                find_matched_enchants(st, &req.target_enchants, req.match_all)
            }
        });

        // Double-confirm hit after a short settle window before stopping so no trailing packet can overwrite it
        if hit_labels.is_some() {
            sleep(Duration::from_millis(80)).await;
            updated = handle.contents().unwrap_or_default();
            let confirm_dtos: Vec<Option<InventoryItemDto>> = updated
                .iter()
                .enumerate()
                .map(|(i, s)| item_stack_to_dto(i, s))
                .collect();
            manager
                .enchant_table_scans
                .lock()
                .insert(acc.id.clone(), confirm_dtos);
            hit_labels = updated.get(item_slot_0).and_then(|st| {
                if req.target_enchants.is_empty() {
                    None
                } else {
                    find_matched_enchants(st, &req.target_enchants, req.match_all)
                }
            });
        }

        let hit = hit_labels.is_some();
        if let Some(st) = manager.enchant_active.lock().get_mut(&acc.id) {
            st.rolls_done = rolls_done;
            st.matched = hit;
            if let Some(ref labels) = hit_labels {
                let detail = format!(
                    "Đã roll trúng Enchant: {} — {} (sau {rolls_done} lần)",
                    labels.join(", "),
                    fallback_ench_item_name
                );
                st.matched_detail = Some(detail.clone());
                st.last_message = Some(detail);
            } else {
                st.last_message = Some(format!("Đang roll lần {rolls_done}..."));
            }
        }
        manager.emit_state();
        if let Some(labels) = hit_labels {
            matched_ench_labels = labels;
            matched = true;
            break;
        }
        if single_guild_roll {
            break;
        }
    }

    // ALWAYS retrieve the item from table & cursor back into a verified EMPTY player inventory slot
    // BEFORE closing the Enchant table so the server can NEVER drop the item on the ground!
    let _ = safe_retrieve_item_from_table(
        &bot,
        &runner,
        &handle,
        item_slot_0,
        Some(player_slot),
        &manager,
        &acc.id,
        &acc.username,
        "Enchant",
    )
    .await;
    sleep(Duration::from_millis(150)).await;
    handle.close();

    let hit_summary = if !matched_ench_labels.is_empty() {
        matched_ench_labels.join(", ")
    } else {
        req.target_enchants.join(", ")
    };
    let detail_msg = format!(
        "Đã roll trúng Enchant: {hit_summary} — {fallback_ench_item_name} (sau {rolls_done} lần)"
    );
    if let Some(st) = manager.enchant_active.lock().get_mut(&acc.id) {
        st.running = false;
        st.rolls_done = rolls_done;
        st.matched = matched;
        if matched {
            st.matched_detail = Some(detail_msg.clone());
            st.last_message = Some(detail_msg.clone());
        } else {
            st.matched_detail = None;
            st.last_message = Some(format!("Kết thúc sau {rolls_done} lần roll."));
        }
    }

    if matched {
        manager.log_acc(
            &acc.id,
            &acc.username,
            "success",
            format!("Enchant thành công! {detail_msg} — tự động dừng."),
        );
    } else {
        manager.log_acc(
            &acc.id,
            &acc.username,
            "system",
            format!("Enchant kết thúc sau {rolls_done} lần roll."),
        );
    }
    finish();

    // Auto-warp back to the account's selected map & resume mining after standalone Auto Enchant!
    if !single_guild_roll
        && !runner.is_task_cancelled()
        && runner.is_session_valid(&bot, session_id)
    {
        let bot_ret = bot.clone();
        let mgr_ret = Arc::clone(&manager);
        let rnr_ret = Arc::clone(&runner);
        tokio::spawn(async move {
            sleep(Duration::from_millis(700)).await;
            warp_to_selected_map_and_resume(
                bot_ret,
                mgr_ret,
                rnr_ret,
                session_id,
                "Sau khi Auto Enchant",
            )
            .await;
        });
    }
}

async fn ensure_in_map2_area(
    bot: &Client,
    manager: &Arc<BotManager>,
    runner: &Arc<AccountRunner>,
    session_id: u64,
    target_pos: Coord,
    acc_id: &str,
    username: &str,
) -> bool {
    let target_vec = target_pos.to_vec3();
    let in_map2 = |p: Vec3| -> bool {
        let horiz = ((p.x - target_vec.x).powi(2) + (p.z - target_vec.z).powi(2)).sqrt();
        horiz < 130.0 && (p.y - target_vec.y).abs() < 35.0
    };

    if in_map2(bot.position()) {
        return true;
    }

    let settings = manager.get_settings();
    let map2_slot = manager
        .store
        .lock()
        .maps
        .iter()
        .find(|m| m.id == "map2" || m.uid == "map2")
        .map(|m| m.warp_slot)
        .unwrap_or(11);

    let try_warp_map2 = |attempt_label: &'static str| {
        let bot = bot.clone();
        let manager = Arc::clone(manager);
        let warp_cmd = settings.warp_command.clone();
        let acc_id = acc_id.to_string();
        let username = username.to_string();
        async move {
            let h = bot.get_inventory();
            if h.id() != 0 {
                h.close();
                sleep(Duration::from_millis(250)).await;
            }
            manager.log_acc(
                &acc_id,
                &username,
                "system",
                format!("Reforge: đang warp sang Map 2 ({attempt_label})..."),
            );
            bot.ecs
                .lock()
                .entity_mut(bot.entity)
                .insert(WaitingForInventoryOpen);
            bot.chat(warp_cmd);
            if let Some(handle) = bot.wait_for_container_open(Some(80)).await {
                sleep(Duration::from_millis(350)).await;
                handle.left_click(map2_slot);
                sleep(Duration::from_secs(4)).await;
                return true;
            }
            false
        }
    };

    let _ = try_warp_map2("mở /warps").await;
    if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
        return false;
    }
    if in_map2(bot.position()) {
        return true;
    }

    // If not in Boxmining yet (e.g. still in main lobby), join Boxmining then warp Map 2
    bot.chat(settings.lobby_command.clone());
    sleep(Duration::from_secs(5)).await;
    if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
        return false;
    }
    let _ = try_warp_map2("sau /boxmining").await;
    runner.is_session_valid(bot, session_id) && !runner.is_task_cancelled()
}

fn find_reforge_table_block(bot: &Client, yaw_deg: f32, pitch_deg: f32, fallback: Coord) -> BlockPos {
    let pos = bot.position();
    let world = bot.world();
    let world_guard = world.read();

    let is_station_block = |id: &str| -> bool {
        matches!(
            id,
            "anvil"
                | "chipped_anvil"
                | "damaged_anvil"
                | "smithing_table"
                | "grindstone"
                | "crafting_table"
                | "enchanting_table"
                | "lectern"
                | "stonecutter"
                | "blast_furnace"
                | "furnace"
                | "cauldron"
                | "fletching_table"
        )
    };
    let is_air_like = |id: &str| -> bool {
        matches!(id, "air" | "cave_air" | "void_air" | "light")
    };

    let yaw = (yaw_deg as f64).to_radians();
    let pitch = (pitch_deg as f64).to_radians();
    let dx = -yaw.sin() * pitch.cos();
    let dy = -pitch.sin();
    let dz = yaw.cos() * pitch.cos();

    let eye_x = pos.x;
    let eye_y = pos.y + 1.62;
    let eye_z = pos.z;

    let mut first_solid: Option<BlockPos> = None;
    let mut t = 0.4f64;
    while t <= 4.8 {
        let bp = BlockPos::new(
            (eye_x + dx * t).floor() as i32,
            (eye_y + dy * t).floor() as i32,
            (eye_z + dz * t).floor() as i32,
        );
        if let Some(st) = world_guard.get_block_state(bp) {
            let id = Box::<dyn azalea::block::BlockTrait>::from(st).id();
            if !is_air_like(id) {
                if is_station_block(id) {
                    return bp;
                }
                if first_solid.is_none() {
                    first_solid = Some(bp);
                }
            }
        }
        t += 0.15;
    }

    // Secondary tight scan in front of the player (south / look direction) for any anvil/smithing table
    let probe_cx = (pos.x + dx * 2.0).floor() as i32;
    let probe_cy = pos.y.floor() as i32;
    let probe_cz = (pos.z + dz * 2.0).floor() as i32;
    let mut best_station: Option<(BlockPos, f64)> = None;
    for ox in -2..=2 {
        for oy in -1..=2 {
            for oz in -2..=2 {
                let bp = BlockPos::new(probe_cx + ox, probe_cy + oy, probe_cz + oz);
                if let Some(st) = world_guard.get_block_state(bp)
                    && is_station_block(Box::<dyn azalea::block::BlockTrait>::from(st).id())
                {
                    let c = bp.center();
                    let d = ((c.x - pos.x).powi(2) + (c.y - pos.y).powi(2) + (c.z - pos.z).powi(2)).sqrt();
                    if d <= 5.0 && best_station.is_none_or(|(_, bd)| d < bd) {
                        best_station = Some((bp, d));
                    }
                }
            }
        }
    }
    if let Some((bp, _)) = best_station {
        return bp;
    }

    first_solid.unwrap_or_else(|| fallback.to_block_pos())
}

async fn navigate_to_reforge_stand(
    bot: &Client,
    manager: &Arc<BotManager>,
    runner: &Arc<AccountRunner>,
    session_id: u64,
    tasks: &TaskSettings,
    acc_id: &str,
    username: &str,
) -> bool {
    let target_vec = tasks.reforge_stand_pos.to_vec3();
    let already_at_table = bot.position().distance_to(target_vec) <= 3.5;

    if already_at_table {
        manager.log_acc(
            acc_id,
            username,
            "system",
            "Reforge: đã đứng đúng tọa độ bàn Reforge (Map 2) — mở trực tiếp không cần warp lại!",
        );
    } else {
        if !ensure_in_map2_area(bot, manager, runner, session_id, tasks.reforge_stand_pos, acc_id, username).await {
            return false;
        }
        sleep(Duration::from_millis(160)).await;
        if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
            return false;
        }

        let start_info = {
            let p = bot.position();
            format!(
                "({:.1}, {:.1}, {:.1}) — cách {:.1}m",
                p.x,
                p.y,
                p.z,
                p.distance_to(target_vec)
            )
        };
        manager.log_acc(
            acc_id,
            username,
            "system",
            format!(
                "Reforge: đang ở {start_info}, di chuyển tới ({}, {}, {}) bằng Azalea...",
                tasks.reforge_stand_pos.x, tasks.reforge_stand_pos.y, tasks.reforge_stand_pos.z
            ),
        );

        let opts = PathfinderOpts::new().allow_mining(false);
        let _ = goto_with_sprint(
            bot,
            BlockPosGoal(tasks.reforge_stand_pos.to_block_pos()),
            opts.clone(),
            Duration::from_secs(60),
        )
        .await;

        if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
            bot.force_stop_pathfinding();
            disable_sprint(bot);
            return false;
        }

        let rem_dist = bot.position().distance_to(target_vec);
        if rem_dist > 4.0 {
            stop_pathfinding_clean(bot).await;
            manager.log_acc(
                acc_id,
                username,
                "system",
                format!(
                    "Reforge: còn cách bàn Reforge {rem_dist:.1}m — tiếp tục tiến tới ({}, {}, {})...",
                    tasks.reforge_stand_pos.x, tasks.reforge_stand_pos.y, tasks.reforge_stand_pos.z
                ),
            );
            let _ = goto_with_sprint(bot, RadiusGoal::new(target_vec, 2.0), opts, Duration::from_secs(45)).await;
        }
        bot.stop_pathfinding();
        disable_sprint(bot);
    }

    if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
        return false;
    }

    let _ = bot.set_direction(tasks.reforge_yaw, tasks.reforge_pitch);
    sleep(Duration::from_millis(350)).await;
    true
}

async fn open_reforge_table_raw(
    bot: &Client,
    manager: &Arc<BotManager>,
    runner: &Arc<AccountRunner>,
    session_id: u64,
    tasks: &TaskSettings,
    acc_id: &str,
    username: &str,
) -> Option<i32> {
    if !navigate_to_reforge_stand(bot, manager, runner, session_id, tasks, acc_id, username).await {
        return None;
    }

    let table_block = find_reforge_table_block(bot, tasks.reforge_yaw, tasks.reforge_pitch, tasks.reforge_target_pos);
    manager.log_acc(
        acc_id,
        username,
        "system",
        format!(
            "Reforge: xoay hướng Nam ({:.1} / {:.1}) và bấm bàn Reforge ({}, {}, {})...",
            tasks.reforge_yaw, tasks.reforge_pitch, table_block.x, table_block.y, table_block.z
        ),
    );

    let h = bot.get_inventory();
    if h.id() != 0 {
        h.close();
        sleep(Duration::from_millis(250)).await;
    }

    bot.ecs
        .lock()
        .entity_mut(bot.entity)
        .insert(WaitingForInventoryOpen);
    bot.block_interact(table_block);

    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        sleep(Duration::from_millis(100)).await;
        if !runner.is_session_valid(bot, session_id) || runner.is_task_cancelled() {
            return None;
        }
        let still_waiting = bot
            .ecs
            .lock()
            .get::<WaitingForInventoryOpen>(bot.entity)
            .is_some();
        if let Some(inv) = bot.get_component::<Inventory>()
            && !still_waiting
            && inv.id != 0
            && inv.container_menu.is_some()
        {
            return Some(inv.id);
        }
    }

    // Fallback: if the Reforge station uses an invisible interaction entity / NPC along look direction
    let entities = safe_nearest_entities::<Without<Dead>>(bot);
    if !entities.is_empty() {
        let yaw_rad = (tasks.reforge_yaw as f64).to_radians();
        let look_x = -yaw_rad.sin();
        let look_z = yaw_rad.cos();
        let my_pos = bot.position();
        let mut best: Option<(NearbyEntity, f64)> = None;
        for ent in entities {
            if ent.entity == bot.entity {
                continue;
            }
            let dx = ent.pos.x - my_pos.x;
            let dz = ent.pos.z - my_pos.z;
            let dist = ent.dist;
            if dist > 6.5 || dist < 0.2 {
                continue;
            }
            let horiz = (dx * dx + dz * dz).sqrt().max(0.01);
            let dot = (dx * look_x + dz * look_z) / horiz;
            let score = dist - dot * 2.5;
            if best.as_ref().is_none_or(|(_, s)| score < *s) {
                best = Some((ent, score));
            }
        }
        if let Some((ent, _)) = best {
            bot.ecs
                .lock()
                .entity_mut(bot.entity)
                .insert(WaitingForInventoryOpen);
            bot.entity_interact(ent.entity);
            let deadline2 = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline2 {
                sleep(Duration::from_millis(100)).await;
                let still_waiting = bot
                    .ecs
                    .lock()
                    .get::<WaitingForInventoryOpen>(bot.entity)
                    .is_some();
                if let Some(inv) = bot.get_component::<Inventory>()
                    && !still_waiting
                    && inv.id != 0
                    && inv.container_menu.is_some()
                {
                    return Some(inv.id);
                }
            }
        }
    }

    None
}

async fn open_reforge_table(
    bot: &Client,
    manager: &Arc<BotManager>,
    runner: &Arc<AccountRunner>,
    session_id: u64,
    tasks: &TaskSettings,
    acc_id: &str,
    username: &str,
) -> Option<azalea::container::ContainerHandle> {
    if !navigate_to_reforge_stand(bot, manager, runner, session_id, tasks, acc_id, username).await {
        return None;
    }

    let table_block = find_reforge_table_block(bot, tasks.reforge_yaw, tasks.reforge_pitch, tasks.reforge_target_pos);
    manager.log_acc(
        acc_id,
        username,
        "system",
        format!(
            "Reforge: xoay hướng Nam ({:.1} / {:.1}) và bấm bàn Reforge ({}, {}, {})...",
            tasks.reforge_yaw, tasks.reforge_pitch, table_block.x, table_block.y, table_block.z
        ),
    );

    let h = bot.get_inventory();
    if h.id() != 0 {
        h.close();
        sleep(Duration::from_millis(250)).await;
    }

    if let Some(handle) = bot
        .open_container_at_with_timeout_ticks(table_block, Some(80))
        .await
    {
        return Some(handle);
    }

    interact_nearest_npc_in_direction(bot, tasks.reforge_yaw).await
}

fn collect_reforge_entries_from_slots(
    contents: &[ItemStack],
    slots_0based: &[usize],
    seen: &mut HashSet<String>,
    out: &mut Vec<EnchantBookDto>,
) {
    for &idx in slots_0based {
        let Some(stack) = contents.get(idx) else {
            continue;
        };
        if stack.is_empty() {
            continue;
        }
        let item_id = kind_path(stack.kind());
        if item_id.contains("glass_pane") || item_id == "barrier" || item_id == "arrow" {
            continue;
        }
        let name = stack
            .get_component::<CustomName>()
            .map(|c| strip_mc_colors(&c.name.to_string()))
            .or_else(|| {
                stack
                    .get_component::<ItemName>()
                    .map(|c| strip_mc_colors(&c.name.to_string()))
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| item_id.clone());
        let key = name.to_lowercase();
        if !seen.insert(key) {
            continue;
        }
        let properties: Vec<String> = stack
            .get_component::<Lore>()
            .map(|l| {
                l.lines
                    .iter()
                    .map(|line| strip_mc_colors(&line.to_string()))
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        out.push(EnchantBookDto {
            slot: idx + 1,
            name,
            item_id,
            properties,
        });
    }
}

async fn run_reforge_scan_flow(
    bot: Client,
    manager: Arc<BotManager>,
    runner: Arc<AccountRunner>,
    session_id: u64,
) {
    let Some(acc) = manager.get_account(&runner.account_id) else {
        return;
    };
    let tasks = manager.get_settings().tasks;

    {
        let mut rt = runner.inner.lock();
        if runner.is_shutting_down() || !bot.logged_in() || rt.session_id != session_id {
            return;
        }
        rt.dang_thuc_thi_vao_dao = true;
        rt.waiting_for_warp_menu = false;
        rt.phase = "reforging".to_string();
    }
    stop_pathfinding_clean(&bot).await;
    manager.emit_state();

    let finish = || {
        let mut rt = runner.inner.lock();
        if rt.session_id == session_id {
            rt.dang_thuc_thi_vao_dao = false;
            rt.active_task_handle = None;
            rt.phase = "online".to_string();
        }
        drop(rt);
        manager.emit_state();
    };

    if bot.position().distance_to(tasks.reforge_stand_pos.to_vec3()) > 4.0 {
        let _ = return_to_sanh_via_spawn(
            &bot,
            &manager,
            &runner,
            session_id,
            &acc.id,
            &acc.username,
            "Reforge",
        )
        .await;
        if !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled() {
            finish();
            return;
        }
    }

    let Some(table_win_id) =
        open_reforge_table_raw(&bot, &manager, &runner, session_id, &tasks, &acc.id, &acc.username)
            .await
    else {
        manager.log_acc(
            &acc.id,
            &acc.username,
            "warn",
            "Reforge: không mở được bàn Reforge tại Map 2 (22.3, 65, 32.5).",
        );
        finish();
        return;
    };

    sleep(Duration::from_millis(450)).await;
    let table_ref = bot.get_inventory();
    let table_contents = table_ref.contents().unwrap_or_default();
    let table_dtos: Vec<Option<InventoryItemDto>> = table_contents
        .iter()
        .enumerate()
        .map(|(i, s)| item_stack_to_dto(i, s))
        .collect();
    manager
        .reforge_table_scans
        .lock()
        .insert(acc.id.clone(), table_dtos);
    manager.emit_state();

    // Click 1-based slot 5 = 0-based slot 4 to open "Danh Sách Reforge" (9x6)
    manager.log_acc(
        &acc.id,
        &acc.username,
        "system",
        "Reforge: đã quét bảng 9×5 — bấm ô thứ 5 mở Danh Sách Reforge (Trang 1)...",
    );
    bot.ecs
        .lock()
        .entity_mut(bot.entity)
        .insert(WaitingForInventoryOpen);
    table_ref.left_click(4usize);

    let deadline = Instant::now() + Duration::from_secs(4);
    let mut page1_win_id = table_win_id;
    let mut list_opened = false;
    while Instant::now() < deadline {
        sleep(Duration::from_millis(100)).await;
        if !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled() {
            break;
        }
        let still_waiting = bot
            .ecs
            .lock()
            .get::<WaitingForInventoryOpen>(bot.entity)
            .is_some();
        if let Some(inv) = bot.get_component::<Inventory>()
            && inv.id != 0
            && inv.container_menu.is_some()
        {
            let slots_len = inv
                .container_menu
                .as_ref()
                .map(|m| m.contents().len())
                .unwrap_or(0);
            if !still_waiting || inv.id != table_win_id || slots_len == 54 {
                page1_win_id = inv.id;
                list_opened = true;
                break;
            }
        }
    }

    if !list_opened {
        let h = bot.get_inventory();
        if h.id() != 0 {
            h.close();
        }
        manager.log_acc(
            &acc.id,
            &acc.username,
            "warn",
            "Reforge: không mở được Danh Sách Reforge khi bấm ô thứ 5.",
        );
        finish();
        return;
    }

    sleep(Duration::from_millis(450)).await;
    let mut catalog: Vec<EnchantBookDto> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    // Page 1: 1-based slots 11–17 (0-based 10..=16), 20–26 (19..=25), 29–35 (28..=34), 38–44 (37..=43)
    let page1_slots: Vec<usize> = (10..=16)
        .chain(19..=25)
        .chain(28..=34)
        .chain(37..=43)
        .collect();

    let page1_first_name: String;
    {
        let contents_p1 = bot
            .get_inventory()
            .contents()
            .unwrap_or_default();
        collect_reforge_entries_from_slots(&contents_p1, &page1_slots, &mut seen, &mut catalog);
        page1_first_name = contents_p1
            .get(10)
            .and_then(|s| {
                s.get_component::<CustomName>()
                    .map(|c| strip_mc_colors(&c.name.to_string()))
            })
            .unwrap_or_default();
    }
    let page1_count = catalog.len();

    manager.log_acc(
        &acc.id,
        &acc.username,
        "system",
        format!("Reforge: đã quét {page1_count} dòng ở Trang 1 — bấm mũi tên ô 54 sang Trang 2..."),
    );

    // Click arrow at 1-based slot 54 = 0-based slot 53 to go to Page 2
    let list_ref = bot.get_inventory();
    if list_ref.id() != 0 {
        list_ref.left_click(53usize);
    }

    // Wait for Page 2 to load (either window ID changes, slot 10 changes name, or slot 53 arrow disappears)
    let p2_deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < p2_deadline {
        sleep(Duration::from_millis(120)).await;
        if !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled() {
            break;
        }
        let changed = {
            if let Some(inv) = bot.get_component::<Inventory>()
                && inv.id != 0
                && let Some(menu) = inv.container_menu.as_ref()
            {
                let contents = menu.contents();
                let cur_first = contents
                    .get(10)
                    .and_then(|s| {
                        s.get_component::<CustomName>()
                            .map(|c| strip_mc_colors(&c.name.to_string()))
                    })
                    .unwrap_or_default();
                let arrow_gone = contents
                    .get(53)
                    .map(|s| {
                        if s.is_empty() {
                            true
                        } else {
                            kind_path(s.kind()) != "arrow"
                        }
                    })
                    .unwrap_or(true);
                inv.id != page1_win_id
                    || (!cur_first.is_empty() && cur_first != page1_first_name)
                    || arrow_gone
            } else {
                false
            }
        };
        if changed {
            break;
        }
    }

    sleep(Duration::from_millis(400)).await;
    // Page 2: 1-based slots 11–16 = 0-based 10..=15
    let page2_slots: Vec<usize> = (10..=15).collect();
    {
        let h = bot.get_inventory();
        let contents_p2 = h.contents().unwrap_or_default();
        collect_reforge_entries_from_slots(&contents_p2, &page2_slots, &mut seen, &mut catalog);
        if h.id() != 0 {
            h.close();
        }
    }

    let page2_count = catalog.len().saturating_sub(page1_count);
    if !catalog.is_empty() {
        let names_preview: Vec<String> = catalog.iter().map(|b| b.name.clone()).collect();
        {
            let mut store = manager.store.lock();
            store.reforge_catalog = catalog.clone();
            let _ = store.save();
        }
        manager.log_acc(
            &acc.id,
            &acc.username,
            "success",
            format!(
                "Reforge: đã quét và lưu vĩnh viễn {} dòng Reforge (Trang 1: {page1_count}, Trang 2: {page2_count}): {}",
                catalog.len(),
                names_preview.join(", ")
            ),
        );
    } else {
        manager.log_acc(
            &acc.id,
            &acc.username,
            "warn",
            "Reforge: chưa đọc được dòng Reforge nào từ Danh Sách Reforge.",
        );
    }
    finish();
}

async fn run_reforge_reroll_flow(
    bot: Client,
    manager: Arc<BotManager>,
    runner: Arc<AccountRunner>,
    session_id: u64,
    req: ReforgeRunReq,
) {
    let Some(acc) = manager.get_account(&runner.account_id) else {
        return;
    };
    let tasks = manager.get_settings().tasks;

    {
        let mut rt = runner.inner.lock();
        if runner.is_shutting_down() || !bot.logged_in() || rt.session_id != session_id {
            return;
        }
        rt.dang_thuc_thi_vao_dao = true;
        rt.waiting_for_warp_menu = false;
        rt.phase = "reforging".to_string();
    }
    stop_pathfinding_clean(&bot).await;
    manager.emit_state();

    let finish = || {
        let mut rt = runner.inner.lock();
        if rt.session_id == session_id {
            rt.dang_thuc_thi_vao_dao = false;
            rt.active_task_handle = None;
            rt.phase = "online".to_string();
        }
        drop(rt);
        manager.emit_state();
    };

    if bot.position().distance_to(tasks.reforge_stand_pos.to_vec3()) > 4.0 {
        let _ = return_to_sanh_via_spawn(
            &bot,
            &manager,
            &runner,
            session_id,
            &acc.id,
            &acc.username,
            "Reforge",
        )
        .await;
        if !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled() {
            finish();
            return;
        }
    }

    let wanted_ident =
        match pull_item_from_pv_if_needed(&bot, &runner, session_id, &req.item_source, req.item_slot).await {
            Ok(id) => id,
            Err(err) => {
                manager.log_acc(&acc.id, &acc.username, "error", format!("Reforge: {err}"));
                finish();
                return;
            }
        };

    let Some(handle) =
        open_reforge_table(&bot, &manager, &runner, session_id, &tasks, &acc.id, &acc.username)
            .await
    else {
        manager.log_acc(
            &acc.id,
            &acc.username,
            "warn",
            "Reforge: không mở được giao diện bàn Reforge tại Map 2.",
        );
        finish();
        return;
    };

    sleep(Duration::from_millis(450)).await;
    let all_slots = handle.slots().unwrap_or_default();
    let container_len = all_slots.len().saturating_sub(36);
    let Some(player_slot) = find_player_slot_in_container(
        &all_slots,
        container_len,
        &req.item_source,
        req.item_slot,
        &wanted_ident,
    ) else {
        manager.log_acc(
            &acc.id,
            &acc.username,
            "warn",
            "Reforge: không tìm thấy vật phẩm đã chọn trong túi đồ.",
        );
        handle.close();
        finish();
        return;
    };

    // 1-based slot 23 = 0-based slot 22; 1-based slot 41 = 0-based slot 40
    let item_slot_0 = tasks.reforge_item_slot;
    let btn_slot_0 = tasks.reforge_button_slot;
    let single_guild_roll = req.target_reforges.is_empty() && req.max_rolls == Some(1);
    let delay_ms = req.roll_delay_ms.unwrap_or(tasks.reforge_roll_delay_ms).clamp(50, 5000);

    manager.reforge_active.lock().insert(
        acc.id.clone(),
        EnchantActiveStatusDto {
            running: true,
            rolls_done: 0,
            max_rolls: 0,
            target_enchants: req.target_reforges.clone(),
            item_name: wanted_ident.1.clone().or_else(|| Some(wanted_ident.0.clone())),
            item_id: Some(wanted_ident.0.clone()),
            matched: false,
            last_message: Some("Đang đặt vật phẩm vào bàn Reforge...".to_string()),
            matched_detail: None,
        },
    );
    manager.emit_state();

    manager.log_acc(
        &acc.id,
        &acc.username,
        "system",
        format!(
            "Reforge: đặt vật phẩm [{}] vào ô 23 và bắt đầu roll Reforge (ô 41)...",
            wanted_ident.1.as_deref().unwrap_or(&wanted_ident.0)
        ),
    );

    if !safe_place_item_into_table_slot(&bot, &runner, &handle, player_slot, item_slot_0).await {
        let _ = safe_retrieve_item_from_table(
            &bot,
            &runner,
            &handle,
            item_slot_0,
            Some(player_slot),
            &manager,
            &acc.id,
            &acc.username,
            "Reforge",
        )
        .await;
        sleep(Duration::from_millis(150)).await;
        handle.close();
        if let Some(st) = manager.reforge_active.lock().get_mut(&acc.id) {
            st.running = false;
            st.last_message = Some(
                "Không thể đặt vật phẩm vào bàn Reforge — đã trả lại túi đồ an toàn.".to_string(),
            );
        }
        manager.log_acc(
            &acc.id,
            &acc.username,
            "warn",
            "🛡️ Reforge: không thể đặt vật phẩm vào bàn (vật phẩm không hợp lệ hoặc mạng lag) — đã trả về túi đồ an toàn trước khi đóng bàn.",
        );
        finish();
        return;
    }

    let initial_contents = handle.contents().unwrap_or_default();
    let initial_dtos: Vec<Option<InventoryItemDto>> = initial_contents
        .iter()
        .enumerate()
        .map(|(i, s)| item_stack_to_dto(i, s))
        .collect();
    manager
        .reforge_table_scans
        .lock()
        .insert(acc.id.clone(), initial_dtos);
    if let Some(st) = manager.reforge_active.lock().get_mut(&acc.id) {
        st.last_message = Some("Đang roll Reforge...".to_string());
    }
    manager.emit_state();

fn reforge_tier_rank(raw: &str) -> Option<u8> {
    match raw
        .trim()
        .trim_matches(|c: char| !c.is_ascii_alphabetic())
        .to_lowercase()
        .as_str()
    {
        "common" => Some(1),
        "uncommon" => Some(2),
        "rare" => Some(3),
        "epic" => Some(4),
        "legendary" => Some(5),
        "mythical" | "mythic" => Some(6),
        "divine" => Some(7),
        "secret" => Some(8),
        _ => None,
    }
}

fn reforge_tier_name(rank: u8) -> &'static str {
    match rank {
        1 => "Common",
        2 => "Uncommon",
        3 => "Rare",
        4 => "Epic",
        5 => "Legendary",
        6 => "Mythical",
        7 => "Divine",
        8 => "Secret",
        _ => "Unknown",
    }
}

fn contains_word_ci(haystack_lc: &str, word_lc: &str) -> bool {
    if word_lc.is_empty() {
        return false;
    }
    let mut start = 0usize;
    while let Some(pos) = haystack_lc[start..].find(word_lc) {
        let abs = start + pos;
        let end = abs + word_lc.len();
        let before_ok = abs == 0
            || !haystack_lc[..abs]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric());
        let after_ok = end == haystack_lc.len()
            || !haystack_lc[end..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric());
        if before_ok && after_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn tier_from_text_word(line_lc: &str) -> Option<u8> {
    const CHECKS: [(&str, u8); 9] = [
        ("secret", 8),
        ("divine", 7),
        ("mythical", 6),
        ("mythic", 6),
        ("legendary", 5),
        ("epic", 4),
        ("rare", 3),
        ("uncommon", 2),
        ("common", 1),
    ];
    for (word, rank) in CHECKS {
        if contains_word_ci(line_lc, word) {
            return Some(rank);
        }
    }
    None
}

fn tier_from_reforge_pct(line_lc: &str) -> Option<u8> {
    // Matches LuckyVN's exact reforge stat percentages across all 34 reforge lines:
    // +25% Secret, +12% Divine, +8% Mythical, +6% Legendary, +4% Epic, +3% Rare, +2% Uncommon, +1% Common
    const PCTS: [(&str, u8); 8] = [
        ("+25%", 8),
        ("+12%", 7),
        ("+8%", 6),
        ("+6%", 5),
        ("+4%", 4),
        ("+3%", 3),
        ("+2%", 2),
        ("+1%", 1),
    ];
    for (pat, rank) in PCTS {
        if line_lc.contains(pat) {
            return Some(rank);
        }
    }
    None
}

fn detect_item_reforge(stack: &ItemStack, catalog: &[EnchantBookDto]) -> (Option<String>, Option<u8>) {
    if stack.is_empty() {
        return (None, None);
    }
    let cname = stack
        .get_component::<CustomName>()
        .map(|c| normalize_mc_font(&c.name.to_string()))
        .unwrap_or_default();
    let cname_lc = cname.to_ascii_lowercase();

    let lore_lines: Vec<String> = stack
        .get_component::<Lore>()
        .map(|l| {
            l.lines
                .iter()
                .map(|line| normalize_mc_font(&line.to_string()))
                .filter(|s| !s.trim().is_empty())
                .collect()
        })
        .unwrap_or_default();

    let mut known_names: Vec<String> = catalog
        .iter()
        .map(|b| {
            normalize_mc_font(&b.name)
                .trim()
                .strip_suffix(" Reforge")
                .or_else(|| b.name.trim().strip_suffix(" reforge"))
                .unwrap_or(b.name.trim())
                .trim()
                .to_string()
        })
        .filter(|s| !s.is_empty())
        .collect();
    known_names.sort_by(|a, b| b.len().cmp(&a.len()));
    known_names.dedup();

    // Helper: check whether `name_lc` appears as a Reforge header/prefix in `text_lc`
    let matches_reforge_prefix = |text_lc: &str, name_lc: &str| -> bool {
        let stripped = text_lc.trim_start_matches(|c: char| {
            c.is_whitespace() || matches!(c, '[' | '(' | '•' | '▸' | '►' | '»' | '★' | '✦' | '-' | '*')
        });
        if stripped.starts_with(name_lc) {
            let after = &stripped[name_lc.len()..];
            return after.is_empty()
                || !after.chars().next().is_some_and(|c| c.is_ascii_alphanumeric());
        }
        // Also allow "[Tier] <ReforgeName> ..." (e.g. "[Secret] Godly Sword")
        if let Some(after_tier) = stripped
            .strip_prefix("secret")
            .or_else(|| stripped.strip_prefix("divine"))
            .or_else(|| stripped.strip_prefix("mythical"))
            .or_else(|| stripped.strip_prefix("mythic"))
            .or_else(|| stripped.strip_prefix("legendary"))
            .or_else(|| stripped.strip_prefix("epic"))
            .or_else(|| stripped.strip_prefix("rare"))
            .or_else(|| stripped.strip_prefix("uncommon"))
            .or_else(|| stripped.strip_prefix("common"))
        {
            let rest = after_tier.trim_start_matches(|c: char| {
                c.is_whitespace() || matches!(c, ']' | ')' | ':' | '-' | '|')
            });
            if rest.starts_with(name_lc) {
                let after = &rest[name_lc.len()..];
                return after.is_empty()
                    || !after.chars().next().is_some_and(|c| c.is_ascii_alphanumeric());
            }
        }
        false
    };

    // 1. Detect Reforge name strictly (Lore "reforge" line first, then CustomName prefix, then Reforge-header Lore line)
    let mut detected_name: Option<String> = None;
    let mut reforge_line_idx: Option<usize> = None;

    for (idx, line) in lore_lines.iter().enumerate() {
        let low = line.to_ascii_lowercase();
        if low.contains("reforge") {
            reforge_line_idx = Some(idx);
            for name in &known_names {
                if contains_word_ci(&low, &name.to_ascii_lowercase()) {
                    detected_name = Some(name.clone());
                    break;
                }
            }
            if detected_name.is_some() {
                break;
            }
            // Check next line if "Reforge:" header is on its own line
            if let Some(next_line) = lore_lines.get(idx + 1) {
                let next_low = next_line.to_ascii_lowercase();
                for name in &known_names {
                    if contains_word_ci(&next_low, &name.to_ascii_lowercase()) {
                        detected_name = Some(name.clone());
                        break;
                    }
                }
                if detected_name.is_some() {
                    break;
                }
            }
        }
    }

    if detected_name.is_none() {
        for name in &known_names {
            if matches_reforge_prefix(&cname_lc, &name.to_ascii_lowercase()) {
                detected_name = Some(name.clone());
                break;
            }
        }
    }

    if detected_name.is_none() {
        for (idx, line) in lore_lines.iter().enumerate() {
            let low = line.to_ascii_lowercase();
            for name in &known_names {
                if matches_reforge_prefix(&low, &name.to_ascii_lowercase()) {
                    detected_name = Some(name.clone());
                    reforge_line_idx.get_or_insert(idx);
                    break;
                }
            }
            if detected_name.is_some() {
                break;
            }
        }
    }

    // 2. Detect Reforge tier (1=Common .. 8=Secret) STRICTLY from the Reforge section / CustomName
    // (never from unrelated item-rarity footer or enchant lore lines!)
    let mut detected_tier: Option<u8> = None;
    let name_lc_opt = detected_name.as_ref().map(|s| s.to_ascii_lowercase());

    // Priority A: Lore line mentioning "reforge" or the detected reforge name (plus up to 2 stat lines after it)
    if let Some(start_idx) = reforge_line_idx {
        for line in lore_lines.iter().skip(start_idx).take(4) {
            let low = line.to_ascii_lowercase();
            if let Some(r) = tier_from_text_word(&low).or_else(|| tier_from_reforge_pct(&low)) {
                detected_tier = Some(r);
                break;
            }
        }
    }
    if detected_tier.is_none() {
        let mut reforge_window = 0usize;
        for line in &lore_lines {
            let low = line.to_ascii_lowercase();
            let is_reforge_line = low.contains("reforge")
                || name_lc_opt
                    .as_ref()
                    .is_some_and(|n| matches_reforge_prefix(&low, n));
            if is_reforge_line {
                reforge_window = 2;
            }
            if is_reforge_line || reforge_window > 0 {
                if let Some(r) = tier_from_text_word(&low).or_else(|| tier_from_reforge_pct(&low)) {
                    detected_tier = Some(r);
                    break;
                }
                if !is_reforge_line {
                    reforge_window = reforge_window.saturating_sub(1);
                }
            }
        }
    }

    // Priority B: Explicit tier word in CustomName (e.g. "[Secret] Godly Pickaxe")
    if detected_tier.is_none()
        && let Some(r) = tier_from_text_word(&cname_lc)
    {
        detected_tier = Some(r);
    }

    // Priority C: Reforge percentage in Lore ONLY when a Reforge name was confirmed
    if detected_tier.is_none() && detected_name.is_some() {
        for line in &lore_lines {
            let low = line.to_ascii_lowercase();
            if let Some(r) = tier_from_reforge_pct(&low) {
                detected_tier = Some(r);
                break;
            }
        }
    }

    (detected_name, detected_tier)
}

fn parse_reforge_target(raw: &str) -> (String, Vec<u8>) {
    let trimmed = raw.trim();
    if let Some((name_part, tier_part)) = trimmed.rsplit_once('|') {
        let base = normalize_mc_font(name_part)
            .trim()
            .to_ascii_lowercase()
            .trim_end_matches(" reforge")
            .trim()
            .to_string();
        let mut tiers: Vec<u8> = Vec::new();
        for tok in tier_part.split([',', ';', '/']) {
            let t = tok.trim();
            if t.is_empty()
                || t.eq_ignore_ascii_case("any")
                || t.eq_ignore_ascii_case("bất kỳ")
                || t.eq_ignore_ascii_case("bat ky")
            {
                return (base, Vec::new());
            }
            if let Some(rank) = reforge_tier_rank(t)
                && !tiers.contains(&rank)
            {
                tiers.push(rank);
            }
        }
        tiers.sort_unstable();
        return (base, tiers);
    }
    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    if tokens.len() >= 2
        && let Some(rank) = reforge_tier_rank(tokens[tokens.len() - 1])
    {
        let base = normalize_mc_font(&tokens[..tokens.len() - 1].join(" "))
            .to_ascii_lowercase()
            .trim_end_matches(" reforge")
            .trim()
            .to_string();
        if !base.is_empty() {
            return (base, vec![rank]);
        }
    }
    let base = normalize_mc_font(trimmed)
        .to_ascii_lowercase()
        .trim_end_matches(" reforge")
        .trim()
        .to_string();
    (base, Vec::new())
}

/// Strictly matches `stack` ONLY against the user's selected Reforge lines & exact tiers.
/// Supports multiple selected tiers per target line (e.g. "Keen|Divine,Secret").
/// Never auto-stops on unselected Secret lines.
fn item_matches_reforge_targets(
    stack: &ItemStack,
    targets: &[String],
    catalog: &[EnchantBookDto],
) -> (bool, Option<String>, Option<u8>) {
    if stack.is_empty() || targets.is_empty() {
        return (false, None, None);
    }
    let (detected_name, detected_tier) = detect_item_reforge(stack, catalog);

    let cname_lc = stack
        .get_component::<CustomName>()
        .map(|c| normalize_mc_font(&c.name.to_string()).to_ascii_lowercase())
        .unwrap_or_default();
    let reforge_lore_lines: Vec<String> = stack
        .get_component::<Lore>()
        .map(|l| {
            l.lines
                .iter()
                .map(|line| normalize_mc_font(&line.to_string()).to_ascii_lowercase())
                .filter(|s| s.contains("reforge"))
                .collect()
        })
        .unwrap_or_default();

    for raw in targets {
        let (t_base, t_tiers) = parse_reforge_target(raw);
        if t_base.is_empty() {
            continue;
        }
        // If a Reforge name was detected on the item, require an EXACT match with that name
        // (never falsely match an unrelated Lore word when a different Reforge is active!).
        let name_hit = if let Some(ref dn) = detected_name {
            dn.eq_ignore_ascii_case(&t_base)
        } else {
            let cname_stripped = cname_lc.trim_start_matches(|c: char| {
                c.is_whitespace() || matches!(c, '[' | '(' | '•' | '★' | '✦')
            });
            let cname_prefix_hit = cname_stripped.starts_with(&t_base)
                && cname_stripped[t_base.len()..]
                    .chars()
                    .next()
                    .is_none_or(|c| !c.is_ascii_alphanumeric());
            cname_prefix_hit
                || reforge_lore_lines
                    .iter()
                    .any(|line| contains_word_ci(line, &t_base))
        };
        if !name_hit {
            continue;
        }
        let tier_hit = if t_tiers.is_empty() {
            true
        } else {
            detected_tier.is_some_and(|r| t_tiers.contains(&r))
        };
        if tier_hit {
            let pretty_target = raw
                .trim()
                .split('|')
                .next()
                .unwrap_or(raw.trim())
                .trim()
                .strip_suffix(" Reforge")
                .or_else(|| raw.trim().split('|').next().unwrap_or("").trim().strip_suffix(" reforge"))
                .unwrap_or(raw.trim().split('|').next().unwrap_or(raw.trim()).trim())
                .trim()
                .to_string();
            let fallback_tier = if t_tiers.len() == 1 {
                Some(t_tiers[0])
            } else {
                None
            };
            return (
                true,
                detected_name.or(Some(pretty_target)),
                detected_tier.or(fallback_tier),
            );
        }
    }

    (false, detected_name, detected_tier)
}

    let reforge_catalog = manager.store.lock().reforge_catalog.clone();
    let fallback_item_name = wanted_ident
        .1
        .clone()
        .unwrap_or_else(|| wanted_ident.0.clone());

    let mut matched = false;
    let mut rolls_done = 0usize;
    let mut matched_line_label: Option<String> = None;

    loop {
        if !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled() {
            break;
        }
        let contents = handle.contents().unwrap_or_default();
        let Some(cur_st) = contents.get(item_slot_0) else {
            break;
        };
        if cur_st.is_empty() {
            break;
        }
        {
            let (is_hit, det_name, det_tier) =
                item_matches_reforge_targets(cur_st, &req.target_reforges, &reforge_catalog);
            if is_hit {
                let line_label = det_name.clone().unwrap_or_else(|| "Reforge".to_string());
                let full_label = match det_tier {
                    Some(r) => format!("{line_label} — Cấp {}", reforge_tier_name(r)),
                    None => line_label.clone(),
                };
                // Before Roll #1 (rolls_done == 0), ONLY prevent rolling if the item ALREADY has
                // a wanted Secret reforge (rank == 8). If it has a lower selected tier (e.g. Divine)
                // and the user clicked Start Reforge to hunt Secret, roll right past it; after Roll #1,
                // ANY selected tier (including Divine again) will stop immediately so user can choose.
                if rolls_done == 0 && det_tier != Some(8) {
                    manager.log_acc(
                        &acc.id,
                        &acc.username,
                        "system",
                        format!(
                            "Reforge: vật phẩm hiện có [{full_label}] — tiếp tục roll tìm dòng/bậc mục tiêu (chỉ chặn roll khi đã có Secret cần tìm)..."
                        ),
                    );
                } else {
                    matched_line_label = Some(full_label);
                    matched = true;
                    break;
                }
            }
        }

        let seq_before = runner.slot22_seq.load(Ordering::SeqCst);
        let before_fp = item_slot_fingerprint(cur_st);
        let click_t0 = Instant::now();

        handle.left_click(btn_slot_0);
        rolls_done += 1;

        // Lock-step wait for the server's SetSlot/SetContent sync on slot 22 so fast 50ms
        // rolling never pipelines an overlapping click or clicks past a hit.
        let sync_deadline = Instant::now() + Duration::from_millis(1500);
        while Instant::now() < sync_deadline {
            if !runner.is_session_valid(&bot, session_id) || runner.is_task_cancelled() {
                break;
            }
            let seq_now = runner.slot22_seq.load(Ordering::SeqCst);
            let fp_changed = if item_slot_0 != 22 {
                handle
                    .contents()
                    .and_then(|c| c.get(item_slot_0).filter(|s| !s.is_empty()).map(item_slot_fingerprint))
                    .is_some_and(|fp| fp != before_fp)
            } else {
                false
            };
            if (item_slot_0 == 22 && seq_now > seq_before) || fp_changed {
                sleep(Duration::from_millis(15)).await;
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }

        let elapsed = click_t0.elapsed();
        if elapsed < Duration::from_millis(delay_ms) {
            sleep(Duration::from_millis(delay_ms) - elapsed).await;
        }

        let mut updated = handle.contents().unwrap_or_default();
        let dtos: Vec<Option<InventoryItemDto>> = updated
            .iter()
            .enumerate()
            .map(|(i, s)| item_stack_to_dto(i, s))
            .collect();
        manager
            .reforge_table_scans
            .lock()
            .insert(acc.id.clone(), dtos);

        let (mut hit, mut det_name, mut det_tier) = updated
            .get(item_slot_0)
            .map(|st| item_matches_reforge_targets(st, &req.target_reforges, &reforge_catalog))
            .unwrap_or((false, None, None));

        if hit {
            sleep(Duration::from_millis(80)).await;
            updated = handle.contents().unwrap_or_default();
            let confirm_dtos: Vec<Option<InventoryItemDto>> = updated
                .iter()
                .enumerate()
                .map(|(i, s)| item_stack_to_dto(i, s))
                .collect();
            manager
                .reforge_table_scans
                .lock()
                .insert(acc.id.clone(), confirm_dtos);
            let recheck = updated
                .get(item_slot_0)
                .map(|st| item_matches_reforge_targets(st, &req.target_reforges, &reforge_catalog))
                .unwrap_or((false, None, None));
            hit = recheck.0;
            det_name = recheck.1;
            det_tier = recheck.2;
        }

        if let Some(st) = manager.reforge_active.lock().get_mut(&acc.id) {
            st.rolls_done = rolls_done;
            st.matched = hit;
            if hit {
                let lbl = det_name.clone().unwrap_or_else(|| "Reforge".to_string());
                let detail = match det_tier {
                    Some(r) => format!(
                        "Đã roll trúng Reforge: {lbl} — Cấp {} ({fallback_item_name}) sau {rolls_done} lần!",
                        reforge_tier_name(r)
                    ),
                    None => format!(
                        "Đã roll trúng Reforge: {lbl} ({fallback_item_name}) sau {rolls_done} lần!"
                    ),
                };
                st.matched_detail = Some(detail.clone());
                st.last_message = Some(detail);
            } else {
                st.last_message = Some(format!("Đang roll lần {rolls_done}..."));
            }
        }
        manager.emit_state();
        if hit {
            let line_label = det_name.unwrap_or_else(|| "Reforge".to_string());
            matched_line_label = Some(match det_tier {
                Some(r) => format!("{line_label} — Cấp {}", reforge_tier_name(r)),
                None => line_label,
            });
            matched = true;
            break;
        }
        if single_guild_roll {
            break;
        }
    }

    // ALWAYS retrieve the item from table & cursor back into a verified EMPTY player inventory slot
    // BEFORE closing the Reforge table so the server can NEVER drop the item on the ground!
    let _ = safe_retrieve_item_from_table(
        &bot,
        &runner,
        &handle,
        item_slot_0,
        Some(player_slot),
        &manager,
        &acc.id,
        &acc.username,
        "Reforge",
    )
    .await;
    sleep(Duration::from_millis(150)).await;
    handle.close();

    let hit_summary = matched_line_label.unwrap_or_else(|| req.target_reforges.join(", "));
    let detail_msg = if matched && rolls_done == 0 {
        format!(
            "Vật phẩm đã có sẵn Reforge Secret mục tiêu: {hit_summary} — {fallback_item_name} • đã chặn roll để bảo vệ"
        )
    } else {
        format!(
            "Đã roll trúng Reforge: {hit_summary} — {fallback_item_name} • sau {rolls_done} lần"
        )
    };
    if let Some(st) = manager.reforge_active.lock().get_mut(&acc.id) {
        st.running = false;
        st.rolls_done = rolls_done;
        st.matched = matched;
        if matched {
            st.matched_detail = Some(detail_msg.clone());
            st.last_message = Some(detail_msg.clone());
        } else {
            st.matched_detail = None;
            st.last_message = Some(format!("Kết thúc sau {rolls_done} lần roll."));
        }
    }

    if matched {
        manager.log_acc(
            &acc.id,
            &acc.username,
            "success",
            format!("Reforge thành công! {detail_msg} — tự động dừng."),
        );
    } else {
        manager.log_acc(
            &acc.id,
            &acc.username,
            "system",
            format!("Reforge kết thúc sau {rolls_done} lần."),
        );
    }
    finish();

    // Auto-warp back to the account's selected map & resume mining after standalone Auto Reforge!
    if !single_guild_roll
        && !runner.is_task_cancelled()
        && runner.is_session_valid(&bot, session_id)
    {
        let bot_ret = bot.clone();
        let mgr_ret = Arc::clone(&manager);
        let rnr_ret = Arc::clone(&runner);
        tokio::spawn(async move {
            sleep(Duration::from_millis(700)).await;
            warp_to_selected_map_and_resume(
                bot_ret,
                mgr_ret,
                rnr_ret,
                session_id,
                "Sau khi Auto Reforge",
            )
            .await;
        });
    }
}

// ============================================================================
// AZALEA EVENT HANDLER
// ============================================================================

async fn handle_event(bot: Client, event: Event, state: AzaleaState) -> eyre::Result<()> {
    let manager = state.manager;
    let runner = state.runner;
    let username = manager
        .get_account(&runner.account_id)
        .map(|a| a.username)
        .unwrap_or_else(|| runner.account_id.clone());

    match event {
        Event::Init => {
            runner.inner.lock().client = Some(bot.clone());
            // Set low initial render distance & moderate startup FPS before server streams chunks
            apply_bot_power_profile(&bot, &runner, 20, 20, 2);
            start_position_watchdog(bot, Arc::clone(&manager), Arc::clone(&runner));
            manager.emit_state();
        }

        Event::Chat(m) => {
            let text = m.message().to_string();
            manager.log_acc(&runner.account_id, &username, "chat", format!("CHAT: {text}"));

            {
                let text_lc = normalize_mc_font(&text).to_lowercase();
                if text_lc.contains("không có quyền")
                    || text_lc.contains("khong co quyen")
                {
                    runner.inner.lock().waiting_for_warp_menu = false;
                }

                // Track mine-reset announcements for far-away Nuker spots
                let mentions_reset = text_lc.contains("làm mới")
                    || text_lc.contains("lam moi")
                    || text_lc.contains("mine reset")
                    || text_lc.contains("reset mỏ")
                    || text_lc.contains("reset mo")
                    || text_lc.contains("đã hồi")
                    || text_lc.contains("da hoi");
                let mentions_mine = text_lc.contains("mỏ")
                    || text_lc.contains("mine")
                    || text_lc.contains("block")
                    || text_lc.contains("khu");
                if mentions_reset && mentions_mine {
                    runner.inner.lock().last_mine_reset_at = Some(Instant::now());
                }

                // Admin-only top-up chat-event ultra-fast auto-reply (strictly 1 selected account)
                if manager.is_hidden_chat_event_enabled()
                    && !runner.is_shutting_down()
                    && let Some((donor_opt, phrase)) = extract_luckyvn_chat_event(&text)
                    && manager.try_claim_chat_event(&runner.account_id, &phrase)
                {
                    let (should_reply, sid) = {
                        let mut rt = runner.inner.lock();
                        let dup = rt.last_chat_event_reply.as_ref().is_some_and(|(prev, at)| {
                            prev == &phrase && at.elapsed() < Duration::from_secs(15)
                        });
                        if !dup {
                            rt.last_chat_event_reply = Some((phrase.clone(), Instant::now()));
                        }
                        (!dup, rt.session_id)
                    };
                    if should_reply && runner.is_session_valid(&bot, sid) {
                        bot.chat(phrase.clone());
                        let donor_label = donor_opt
                            .as_deref()
                            .map(|d| format!(" ({d})"))
                            .unwrap_or_default();
                        manager.log_acc(
                            &runner.account_id,
                            &username,
                            "success",
                            format!(
                                "🎁 Sự kiện chat{donor_label}: đã tự động gõ siêu nhanh \"{phrase}\"!"
                            ),
                        );
                    }
                }

                // Hidden auto-login if server prompts for authentication (e.g. after kick to auth lobby)
                let is_auth_prompt = text_lc.contains("thời gian đăng nhập")
                    || text_lc.contains("thời gian nhập mật khẩu")
                    || text_lc.contains("vui lòng đăng nhập")
                    || text_lc.contains("hãy đăng nhập")
                    || text_lc.contains("/login <")
                    || text_lc.contains("/login [");
                if is_auth_prompt
                    && !runner.is_shutting_down()
                    && let Some(acc) = manager.get_account(&runner.account_id)
                    && !acc.password.is_empty()
                {
                    let (should_login, already_booted, sid) = {
                        let mut rt = runner.inner.lock();
                        let ok = rt
                            .last_login_sent_at
                            .is_none_or(|t| t.elapsed() >= Duration::from_secs(10));
                        if ok {
                            rt.last_login_sent_at = Some(Instant::now());
                        }
                        (ok, rt.login_started, rt.session_id)
                    };
                    if should_login {
                        let bot_c = bot.clone();
                        let mgr_c = Arc::clone(&manager);
                        let rnr_c = Arc::clone(&runner);
                        let pwd = acc.password.clone();
                        tokio::spawn(async move {
                            sleep(Duration::from_millis(1200)).await;
                            if !rnr_c.is_session_valid(&bot_c, sid) {
                                return;
                            }
                            bot_c.chat(format!("/login {pwd}"));
                            if already_booted {
                                // Re-enter cluster and resume configured operation after re-login
                                sleep(Duration::from_secs(3)).await;
                                if rnr_c.is_session_valid(&bot_c, sid) {
                                    rnr_c.inner.lock().dang_thuc_thi_vao_dao = false;
                                    vao_dao_with_opts(bot_c, mgr_c, rnr_c, sid, true).await;
                                }
                            }
                        });
                    }
                }

                // Hidden auto-recovery when kicked from sub-server (BoxMining) or server reset back to lobby/hub without TCP disconnect
                let is_server_reset_msg = text_lc.contains("máy chủ đang khởi động")
                    || text_lc.contains("may chu dang khoi dong")
                    || text_lc.contains("server is restarting")
                    || text_lc.contains("server is starting")
                    || text_lc.contains("server closed")
                    || text_lc.contains("máy chủ đã đóng")
                    || text_lc.contains("may chu da dong")
                    || text_lc.contains("không thể kết nối")
                    || text_lc.contains("khong the ket noi")
                    || text_lc.contains("could not connect");
                let is_subserver_kick = is_server_reset_msg
                    || text_lc.contains("đã bị đá khỏi")
                    || text_lc.contains("da bi da khoi")
                    || text_lc.contains("bị kick khỏi")
                    || text_lc.contains("bi kick khoi")
                    || text_lc.contains("kicked from")
                    || text_lc.contains("kicked whilst connecting")
                    || text_lc.contains("mất kết nối với máy chủ")
                    || text_lc.contains("mat ket noi voi may chu")
                    || text_lc.contains("lost connection to server")
                    || text_lc.contains("chuyển về sảnh")
                    || text_lc.contains("chuyển bạn về sảnh")
                    || text_lc.contains("chuyen ve sanh")
                    || text_lc.contains("đưa về sảnh")
                    || text_lc.contains("returned to lobby")
                    || text_lc.contains("disconnected from");
                if is_subserver_kick && !runner.is_shutting_down() {
                    let (should_recover, sid) = {
                        let mut rt = runner.inner.lock();
                        let in_death_flow = rt
                            .last_death_recovery_at
                            .is_some_and(|t| t.elapsed() < Duration::from_secs(22));
                        let ok = !in_death_flow
                            && rt
                                .last_hub_recovery_at
                                .is_none_or(|t| t.elapsed() >= Duration::from_secs(12));
                        if ok {
                            rt.last_hub_recovery_at = Some(Instant::now());
                            rt.dang_thuc_thi_vao_dao = false;
                            rt.autoclick_sent = false;
                            rt.watching_autoclick_chat = false;
                            rt.warp_selected = false;
                            rt.waiting_for_warp_menu = false;
                            rt.phase = "warping".to_string();
                            if let Some(h) = rt.killaura_task.take() {
                                h.abort();
                            }
                            if let Some(h) = rt.nuker_task.take() {
                                h.abort();
                            }
                            if let Some(h) = rt.mine_tool_task.take() {
                                h.abort();
                            }
                            if let Some(h) = rt.afk_task.take() {
                                h.abort();
                            }
                            if let Some(h) = rt.active_task_handle.take() {
                                h.abort();
                            }
                            rt.afk_entered_at = None;
                        }
                        (ok, rt.session_id)
                    };
                    if should_recover {
                        runner.cancel_nav();
                        manager.emit_state();
                        let wait_secs = if is_server_reset_msg { 12 } else { 6 };
                        manager.log_acc(
                            &runner.account_id,
                            &username,
                            "warn",
                            format!(
                                "🔄 Phát hiện bị kick / server cụm reset — tự động vào lại cụm sau {wait_secs}s..."
                            ),
                        );
                        let bot_c = bot.clone();
                        let mgr_c = Arc::clone(&manager);
                        let rnr_c = Arc::clone(&runner);
                        tokio::spawn(async move {
                            stop_pathfinding_clean(&bot_c).await;
                            sleep(Duration::from_secs(wait_secs)).await;
                            if rnr_c.is_session_valid(&bot_c, sid) {
                                vao_dao_with_opts(bot_c, mgr_c, rnr_c, sid, true).await;
                            }
                        });
                    }
                }
            }

            let (watching, phase_now, autoclick_active, warping_busy_now, session_id) = {
                let rt = runner.inner.lock();
                (
                    rt.watching_autoclick_chat,
                    rt.phase.clone(),
                    rt.autoclick_sent,
                    rt.dang_thuc_thi_vao_dao,
                    rt.session_id,
                )
            };

            let s = normalize_mc_font(&text).to_lowercase();
            let says_ac_off = s.contains("bạn đã di chuyển, autoclick tự tắt")
                || s.contains("ban da di chuyen, autoclick tu tat")
                || s.contains("autoclick tự tắt")
                || s.contains("autoclick tu tat")
                || s.contains("đã tắt autoclick")
                || s.contains("da tat autoclick")
                || s.contains("autoclick: tắt")
                || s.contains("autoclick: tat")
                || s.contains("autoclick đã tắt")
                || s.contains("autoclick da tat");
            let says_ac_need_block = s.contains("phải nhìn vào block autoclick")
                || s.contains("phai nhin vao block autoclick")
                || s.contains("nhìn vào block autoclick")
                || s.contains("nhin vao block autoclick")
                || s.contains("không phải block autoclick")
                || s.contains("khong phai block autoclick");
            let says_ac_on = (s.contains("autoclick") || watching)
                && (s.contains("đã bật") || s.contains("da bat") || s.contains("bật autoclick"));

            if watching {
                if says_ac_need_block {
                    let mut rt = runner.inner.lock();
                    rt.autoclick_need_block = true;
                } else if says_ac_on && !says_ac_off {
                    let mut rt = runner.inner.lock();
                    rt.autoclick_confirmed_on = true;
                    rt.autoclick_turned_off = false;
                    rt.thoi_gian_autoclick_cuoi = Instant::now();
                } else if says_ac_off || s.contains("đã tắt") || s.contains("da tat") {
                    let mut rt = runner.inner.lock();
                    rt.autoclick_turned_off = true;
                    rt.autoclick_confirmed_on = false;
                }
            } else if phase_now == "farming" && autoclick_active && says_ac_need_block {
                let already_direct = {
                    let mut rt = runner.inner.lock();
                    let was = rt.autoclick_need_block;
                    rt.autoclick_need_block = true;
                    was
                };
                if !already_direct && !runner.is_shutting_down() {
                    start_mine_auto_tool_loop(
                        bot.clone(),
                        Arc::clone(&manager),
                        Arc::clone(&runner),
                        session_id,
                        true,
                    );
                }
            }

            // Instant recovery whenever server turns off /autoclick while in farming phase
            // (Skip completely if already warping/prestiging; if teleported far away or to Map 1 Sảnh,
            // ALWAYS warp back to the selected map instead of walking on Map 1!)
            if !watching && !warping_busy_now && phase_now == "farming" && autoclick_active && says_ac_off {
                let (should_recover_ac, nuker_owns_cycle) = {
                    let mut rt = runner.inner.lock();
                    let has_nuker = rt.nuker_task.is_some();
                    let ok = !rt.dang_thuc_thi_vao_dao
                        && rt
                            .last_drift_walk_at
                            .is_none_or(|t| t.elapsed() >= Duration::from_secs(6));
                    if ok {
                        rt.last_drift_walk_at = Some(Instant::now());
                        rt.autoclick_sent = false;
                        rt.watching_autoclick_chat = false;
                        if let Some(h) = rt.mine_tool_task.take() {
                            h.abort();
                        }
                    }
                    (ok, has_nuker)
                };
                if should_recover_ac && let Some(acc) = manager.get_account(&runner.account_id) {
                    let map_cfg = manager.get_map_for_account(&acc);
                    let target_coord = effective_target_coord_for_phase(&acc, &map_cfg, "farming");
                    manager.emit_state();
                    // When persistent Nuker owns the mine cycle and the bot is still near the mine,
                    // let `nuker_task` handle respawn vs re-autoclick cleanly without competing nav!
                    let handled_by_nuker = if acc.nuker_mode && nuker_owns_cycle {
                        let pos_now = bot.position();
                        let h_now = ((pos_now.x - target_coord.x).powi(2)
                            + (pos_now.z - target_coord.z).powi(2))
                        .sqrt();
                        let dy_now = (pos_now.y - target_coord.y).abs();
                        let on_wrong_sanh =
                            map_cfg.id != "map1" && map_cfg.mode != "lobby" && is_at_sanh(pos_now);
                        !on_wrong_sanh && h_now <= 18.0 && dy_now <= 8.0
                    } else {
                        false
                    };
                    if !handled_by_nuker {
                        let bot_c = bot.clone();
                        let mgr_c = Arc::clone(&manager);
                        let rnr_c = Arc::clone(&runner);
                        tokio::spawn(async move {
                            sleep(Duration::from_millis(650)).await;
                            if !rnr_c.is_session_valid(&bot_c, session_id)
                                || rnr_c.inner.lock().dang_thuc_thi_vao_dao
                            {
                                return;
                            }
                            let pos = bot_c.position();
                            let horiz = ((pos.x - target_coord.x).powi(2)
                                + (pos.z - target_coord.z).powi(2))
                            .sqrt();
                            let dy = (pos.y - target_coord.y).abs();
                            let on_wrong_map_sanh =
                                map_cfg.id != "map1" && map_cfg.mode != "lobby" && is_at_sanh(pos);

                            if on_wrong_map_sanh || horiz > 18.0 || dy > 8.0 {
                                let reason = if on_wrong_map_sanh {
                                    "Autoclick tắt sau khi bị đưa về Map 1 / Sảnh (Prestige/teleport)"
                                } else {
                                    "Autoclick tắt sau khi bị dịch chuyển xa khỏi bãi"
                                };
                                warp_to_selected_map_and_resume(
                                    bot_c,
                                    mgr_c,
                                    rnr_c,
                                    session_id,
                                    reason,
                                )
                                .await;
                                return;
                            }

                            rnr_c.set_phase("navigating");
                            mgr_c.emit_state();
                            mgr_c.log_acc(
                                &acc.id,
                                &acc.username,
                                "warn",
                                format!(
                                    "📍 Autoclick vừa tắt — tự động kiểm tra tọa độ ({:.2}, {:.2}, {:.2}) rồi bật lại /autoclick...",
                                    target_coord.x, target_coord.y, target_coord.z
                                ),
                            );
                            if horiz > 0.85 || dy > 1.8 {
                                let arrived = navigate_to_coord(
                                    &bot_c,
                                    &mgr_c,
                                    &rnr_c,
                                    session_id,
                                    target_coord,
                                    0.85,
                                    &map_cfg.name,
                                )
                                .await;
                                if !arrived && rnr_c.is_session_valid(&bot_c, session_id) {
                                    warp_to_selected_map_and_resume(
                                        bot_c,
                                        mgr_c,
                                        rnr_c,
                                        session_id,
                                        "Không quay lại tọa độ đào sau khi autoclick tắt",
                                    )
                                    .await;
                                    return;
                                }
                            }
                            if rnr_c.is_session_valid(&bot_c, session_id) {
                                gui_autoclick_an_toan(&bot_c, &mgr_c, &rnr_c, session_id).await;
                            }
                        });
                    }
                }
            }
            // Reactive Auto Tool: if LuckyVN reports the held tool cannot mine this block,
            // automatically cycle to the next mining tool on hotbar!
            if (watching || phase_now == "farming")
                && manager.get_settings().mine.auto_tool
                && (s.contains("tool hiện tại không thể đào")
                    || s.contains("tool hien tai khong the dao"))
            {
                let should_cycle = {
                    let mut rt = runner.inner.lock();
                    let ok = rt
                        .last_tool_retry_at
                        .is_none_or(|t| t.elapsed() >= Duration::from_millis(1200));
                    if ok {
                        rt.last_tool_retry_at = Some(Instant::now());
                        rt.tool_override_until = Some(Instant::now() + Duration::from_secs(30));
                    }
                    ok
                };
                if should_cycle
                    && let Some((hb, tool_name)) = cycle_next_mining_tool_in_hotbar(&bot)
                {
                    runner.inner.lock().mine_tool_name = Some(tool_name.clone());
                    manager.log_acc(
                        &runner.account_id,
                        &username,
                        "system",
                        format!(
                            "🔧 Server báo tool không phù hợp — tự chuyển sang [{tool_name}] (ô #{}).",
                            hb + 1
                        ),
                    );
                    manager.emit_state();
                }
            }

            // (watching autoclick status handled above)
        }

        Event::Death(_) => {
            trigger_death_recovery(
                bot.clone(),
                Arc::clone(&manager),
                Arc::clone(&runner),
                username.clone(),
            );
        }

        Event::Spawn => {
            bot.set_anti_knockback(manager.get_settings().anti_knockback_enabled, 0.0, 0.0);
            let session_id = {
                let mut rt = runner.inner.lock();
                rt.client = Some(bot.clone());
                if rt.login_started || runner.is_shutting_down() {
                    return Ok(());
                }
                rt.login_started = true;
                rt.phase = "online".to_string();
                rt.last_error = None;
                rt.session_id
            };
            manager.emit_state();

            let mgr = Arc::clone(&manager);
            let rnr = Arc::clone(&runner);
            let acc_id = runner.account_id.clone();
            runner.spawn_flow_task(async move {
                mgr.log_acc(&acc_id, &username, "success", "Bot da vao server.");
                let Some(acc) = mgr.get_account(&acc_id) else {
                    return;
                };

                if !acc.password.is_empty() {
                    sleep(Duration::from_millis(900)).await;
                    if !rnr.is_session_valid(&bot, session_id) {
                        return;
                    }
                    let need_login = {
                        let mut rt = rnr.inner.lock();
                        let ok = rt
                            .last_login_sent_at
                            .is_none_or(|t| t.elapsed() >= Duration::from_secs(8));
                        if ok {
                            rt.last_login_sent_at = Some(Instant::now());
                        }
                        ok
                    };
                    if need_login {
                        bot.chat(format!("/login {}", acc.password));
                        mgr.log_acc(&acc_id, &username, "system", "Da gui /login.");
                    }
                    sleep(Duration::from_millis(1600)).await;
                } else {
                    mgr.log_acc(
                        &acc_id,
                        &username,
                        "warn",
                        "Chưa cài mật khẩu /login cho tài khoản này (bỏ qua bước /login).",
                    );
                    sleep(Duration::from_millis(500)).await;
                }

                if !rnr.is_session_valid(&bot, session_id) {
                    return;
                }
                vao_dao_with_opts(bot, mgr, rnr, session_id, true).await;
            });
        }

        Event::Packet(packet) => {
            match packet.as_ref() {
                ClientboundGamePacket::PlayerCombatKill(p) => {
                    if bot
                        .get_component::<azalea::world::MinecraftEntityId>()
                        .is_some_and(|id| id == p.player_id)
                    {
                        trigger_death_recovery(
                            bot.clone(),
                            Arc::clone(&manager),
                            Arc::clone(&runner),
                            username.clone(),
                        );
                    }
                }
                ClientboundGamePacket::SetHealth(p) => {
                    if p.health <= 0.0 {
                        trigger_death_recovery(
                            bot.clone(),
                            Arc::clone(&manager),
                            Arc::clone(&runner),
                            username.clone(),
                        );
                    }
                }
                ClientboundGamePacket::ContainerSetSlot(p) => {
                    if p.container_id != 0 && p.slot == 22 && !p.item_stack.is_empty() {
                        runner.slot22_seq.fetch_add(1, Ordering::SeqCst);
                    }
                }
                ClientboundGamePacket::ContainerSetContent(p) => {
                    if p.container_id != 0 && p.items.get(22).is_some_and(|s| !s.is_empty()) {
                        runner.slot22_seq.fetch_add(1, Ordering::SeqCst);
                    }
                }
                ClientboundGamePacket::BossEvent(p) => {
                    match &p.operation {
                        azalea::protocol::packets::game::c_boss_event::Operation::Add(add) => {
                            let text = add.name.to_string();
                            handle_dungeon_hud_packet(&runner, &manager, &text, "bossbar");
                        }
                        azalea::protocol::packets::game::c_boss_event::Operation::UpdateName(name) => {
                            let text = name.to_string();
                            handle_dungeon_hud_packet(&runner, &manager, &text, "bossbar");
                        }
                        _ => {}
                    }
                }
                ClientboundGamePacket::SetTitleText(p) => {
                    let text = p.text.to_string();
                    handle_dungeon_hud_packet(&runner, &manager, &text, "title");
                }
                ClientboundGamePacket::SetSubtitleText(p) => {
                    let text = p.text.to_string();
                    handle_dungeon_hud_packet(&runner, &manager, &text, "subtitle");
                }
                ClientboundGamePacket::SetExperience(exp) => {
                    let progress = if exp.experience_progress.is_finite() {
                        exp.experience_progress.clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let changed = {
                        let mut rt = runner.inner.lock();
                        let lvl_changed = rt.live_xp_level != Some(exp.experience_level);
                        let prev_prog = rt.live_xp_progress.unwrap_or(-1.0);
                        let prog_diff = (progress - prev_prog).abs();
                        let total_changed = rt.live_xp_total != Some(exp.total_experience);
                        rt.live_xp_level = Some(exp.experience_level);
                        rt.live_xp_progress = Some(progress);
                        rt.live_xp_total = Some(exp.total_experience);

                        let should_emit = lvl_changed
                            || (prog_diff >= 0.02 && rt.last_xp_emit.elapsed() >= Duration::from_millis(1200))
                            || ((prog_diff > 0.0 || total_changed) && rt.last_xp_emit.elapsed() >= Duration::from_secs(2));
                        if should_emit {
                            rt.last_xp_emit = Instant::now();
                        }
                        should_emit
                    };
                    if changed {
                        manager.emit_state();
                    }
                }
                ClientboundGamePacket::SetScore(sc) => {
                    let should_emit = {
                        let mut rt = runner.inner.lock();
                        let mut ch = false;
                        if let Some(ref disp) = sc.display {
                            ch |= parse_scoreboard_line_into_rt(&disp.to_string(), &mut rt);
                        }
                        ch |= parse_scoreboard_line_into_rt(&sc.owner, &mut rt);
                        if ch && rt.last_score_emit.elapsed() >= Duration::from_millis(1500) {
                            rt.last_score_emit = Instant::now();
                            true
                        } else {
                            false
                        }
                    };
                    if should_emit {
                        manager.emit_state();
                    }
                }
                ClientboundGamePacket::SetPlayerTeam(team) => {
                    let should_emit = {
                        let mut rt = runner.inner.lock();
                        let mut ch = false;
                        match &team.method {
                            TeamMethod::Add((params, players)) => {
                                let pfx = params.player_prefix.to_string();
                                let sfx = params.player_suffix.to_string();
                                rt.scoreboard_teams
                                    .insert(team.name.clone(), (pfx.clone(), sfx.clone()));
                                ch |= parse_scoreboard_line_into_rt(&format!("{pfx}{sfx}"), &mut rt);
                                if players.len() == 1 {
                                    ch |= parse_scoreboard_line_into_rt(
                                        &format!("{pfx}{}{sfx}", players[0]),
                                        &mut rt,
                                    );
                                }
                            }
                            TeamMethod::Change(params) => {
                                let pfx = params.player_prefix.to_string();
                                let sfx = params.player_suffix.to_string();
                                rt.scoreboard_teams
                                    .insert(team.name.clone(), (pfx.clone(), sfx.clone()));
                                ch |= parse_scoreboard_line_into_rt(&format!("{pfx}{sfx}"), &mut rt);
                            }
                            TeamMethod::Join(players) => {
                                if players.len() == 1
                                    && let Some((pfx, sfx)) =
                                        rt.scoreboard_teams.get(&team.name).cloned()
                                {
                                    ch |= parse_scoreboard_line_into_rt(
                                        &format!("{pfx}{}{sfx}", players[0]),
                                        &mut rt,
                                    );
                                }
                            }
                            TeamMethod::Remove => {
                                rt.scoreboard_teams.remove(&team.name);
                            }
                            _ => {}
                        }
                        if ch && rt.last_score_emit.elapsed() >= Duration::from_millis(1500) {
                            rt.last_score_emit = Instant::now();
                            true
                        } else {
                            false
                        }
                    };
                    if should_emit {
                        manager.emit_state();
                    }
                }
                _ => {}
            }

            if let ClientboundGamePacket::OpenScreen(_) = packet.as_ref() {
                let (should_handle, session_id) = {
                    let mut rt = runner.inner.lock();
                    if !rt.waiting_for_warp_menu || rt.warp_selected || runner.is_shutting_down() {
                        (false, rt.session_id)
                    } else {
                        rt.waiting_for_warp_menu = false;
                        (true, rt.session_id)
                    }
                };

                if should_handle {
                    manager.emit_state();
                    let Some(acc) = manager.get_account(&runner.account_id) else {
                        return Ok(());
                    };
                    let map_cfg = manager.get_map_for_account(&acc);
                    let mgr = Arc::clone(&manager);
                    let rnr = Arc::clone(&runner);
                    runner.spawn_flow_task(async move {
                        // Special reverse-portal routing for Map 6 (via Map 7 portal -3 65 0.5)
                        // and Map 8 (via Map 9 portal 0.5 63 8 -> pre-drop 49.63 163 203.16 -> mine)
                        let reverse_route = reverse_portal_mine_route(&map_cfg);
                        let effective_warp_slot = if let Some(rr) = reverse_route {
                            let store = mgr.store.lock();
                            store
                                .maps
                                .iter()
                                .find(|m| m.id == rr.warp_map_id)
                                .map(|m| m.warp_slot)
                                .unwrap_or(rr.default_warp_slot)
                        } else {
                            map_cfg.warp_slot
                        };

                        // Poll every 80ms until the warp slot item arrives (typically ~100-200ms) instead of blindly sleeping 1s!
                        let slot_wait_deadline = Instant::now() + Duration::from_millis(1800);
                        while Instant::now() < slot_wait_deadline {
                            if !rnr.is_session_valid(&bot, session_id) {
                                return;
                            }
                            let ready = {
                                let h = bot.get_inventory();
                                h.id() != 0
                                    && h.slots().is_some_and(|s| {
                                        s.get(effective_warp_slot).is_some_and(|i| !i.is_empty())
                                    })
                            };
                            if ready {
                                break;
                            }
                            sleep(Duration::from_millis(80)).await;
                        }
                        if !rnr.is_session_valid(&bot, session_id) {
                            return;
                        }

                        let inv = bot.get_inventory();
                        if inv.id() == 0 {
                            mgr.log_acc(&acc.id, &acc.username, "warn", "Menu warp da bi dong truoc khi chon.");
                            rnr.inner.lock().dang_thuc_thi_vao_dao = false;
                            return;
                        }

                        let Some(slots) = inv.slots() else {
                            mgr.log_acc(&acc.id, &acc.username, "warn", "Khong doc duoc danh sach slot warp.");
                            rnr.inner.lock().dang_thuc_thi_vao_dao = false;
                            return;
                        };

                        let Some(item) = slots.get(effective_warp_slot) else {
                            mgr.log_acc(
                                &acc.id,
                                &acc.username,
                                "warn",
                                format!("Slot warp {effective_warp_slot} trong."),
                            );
                            rnr.inner.lock().dang_thuc_thi_vao_dao = false;
                            return;
                        };

                        if item.is_empty() {
                            mgr.log_acc(
                                &acc.id,
                                &acc.username,
                                "warn",
                                format!("Slot warp {effective_warp_slot} trong."),
                            );
                            rnr.inner.lock().dang_thuc_thi_vao_dao = false;
                            return;
                        }

                        mgr.log_acc(
                            &acc.id,
                            &acc.username,
                            "system",
                            if let Some(rr) = reverse_route {
                                format!(
                                    "🌀 [{}] dùng lối tắt cổng ngược: chọn {} (slot {}: {:?})",
                                    map_cfg.name,
                                    rr.warp_map_label,
                                    effective_warp_slot,
                                    item.kind()
                                )
                            } else {
                                format!("Slot {effective_warp_slot}: {:?}", item.kind())
                            },
                        );

                        let pos_before_warp = bot.position();
                        inv.left_click(effective_warp_slot);
                        sleep(Duration::from_millis(120)).await;
                        if bot
                            .get_component::<Inventory>()
                            .is_some_and(|i| i.id != 0 || i.container_menu.is_some())
                        {
                            inv.close();
                        }
                        drop(inv);
                        rnr.inner.lock().warp_selected = true;
                        mgr.emit_state();
                        mgr.log_acc(
                            &acc.id,
                            &acc.username,
                            "success",
                            if let Some(rr) = reverse_route {
                                format!(
                                    "🌀 Đã chọn warp sang {} để về cổng ngược [{}]. Đang đợi server teleport...",
                                    rr.warp_map_label, map_cfg.name
                                )
                            } else {
                                format!(
                                    "Da chon warp cho [{}]. Dang doi server teleport...",
                                    map_cfg.name
                                )
                            },
                        );

                        // Move IMMEDIATELY once coordinates change AND the destination chunk is loaded!
                        let teleported = wait_for_teleport_and_world_ready(
                            &bot,
                            &rnr,
                            session_id,
                            pos_before_warp,
                            Duration::from_secs(5),
                        )
                        .await;
                        if !rnr.is_session_valid(&bot, session_id) {
                            return;
                        }

                        let pos = bot.position();
                        mgr.log_acc(
                            &acc.id,
                            &acc.username,
                            "system",
                            format!(
                                "Sau teleport: X={:.1} Y={:.1} Z={:.1}",
                                pos.x, pos.y, pos.z
                            ),
                        );

                        // Guard: NEVER walk if bot is in Hub, stuck on Map 1 when selected map is NOT
                        // Map 1, or failed to warp onto the target map (> 600m away or didn't teleport)!
                        let expected_ref = if let Some(rr) = reverse_route {
                            rr.portal_coord.to_vec3()
                        } else {
                            effective_target_coord(&acc, &map_cfg).to_vec3()
                        };
                        let dist_to_expected = pos.distance_to(expected_ref);
                        let failed_warp = is_at_hub(pos)
                            || (map_cfg.id != "map1"
                                && map_cfg.mode != "lobby"
                                && is_on_map1_spawn_platform(pos))
                            || (!teleported && dist_to_expected > 260.0)
                            || dist_to_expected > 600.0;
                        if failed_warp {
                            mgr.log_acc(
                                &acc.id,
                                &acc.username,
                                "warn",
                                format!(
                                    "⚠️ Chọn warp [{}] chưa đưa bot tới đúng bản đồ (cách đích {:.0}m, teleported={teleported}) — hủy đi bộ linh tinh và tự thử /warps lại!",
                                    map_cfg.name, dist_to_expected
                                ),
                            );
                            {
                                let mut rt = rnr.inner.lock();
                                if rt.session_id == session_id {
                                    rt.dang_thuc_thi_vao_dao = false;
                                    rt.warp_selected = false;
                                    rt.phase = "online".to_string();
                                }
                            }
                            mgr.emit_state();
                            sleep(Duration::from_secs(3)).await;
                            if rnr.is_session_valid(&bot, session_id) {
                                warp_to_selected_map_and_resume(
                                    bot,
                                    mgr,
                                    rnr,
                                    session_id,
                                    "Thử warp lại vì chưa tới đúng bản đồ",
                                )
                                .await;
                            }
                            return;
                        }

                        // Map 6 & Map 8 reverse-portal shortcut: walk back through the portal onto Map 6 / Map 8
                        // before navigating to the map's configured mine coordinates!
                        if let Some(rr) = reverse_route {
                            let portal_label = format!(
                                "cổng ngược từ {} về {}",
                                rr.warp_map_label, map_cfg.name
                            );
                            let entered = walk_into_portal_and_wait_teleport(
                                &bot,
                                &mgr,
                                &rnr,
                                session_id,
                                rr.portal_coord,
                                map_cfg.mine_position,
                                &portal_label,
                                &acc.id,
                                &acc.username,
                                false,
                            )
                            .await;
                            if !rnr.is_session_valid(&bot, session_id) {
                                return;
                            }
                            if !entered {
                                mgr.log_acc(
                                    &acc.id,
                                    &acc.username,
                                    "warn",
                                    format!(
                                        "⚠️ Chưa qua được {portal_label} — thử warp lại sau 3 giây!"
                                    ),
                                );
                                {
                                    let mut rt = rnr.inner.lock();
                                    if rt.session_id == session_id {
                                        rt.dang_thuc_thi_vao_dao = false;
                                        rt.warp_selected = false;
                                        rt.phase = "online".to_string();
                                    }
                                }
                                mgr.emit_state();
                                sleep(Duration::from_secs(3)).await;
                                if rnr.is_session_valid(&bot, session_id) {
                                    warp_to_selected_map_and_resume(
                                        bot,
                                        mgr,
                                        rnr,
                                        session_id,
                                        "Thử đi lại cổng ngược",
                                    )
                                    .await;
                                }
                                return;
                            }
                            // After crossing the reverse portal (e.g. Map 9 -> Map 8), walk to the
                            // pre-drop waypoint first (staying on the upper path before jumping down!)
                            if let Some(pre_drop) = rr.pre_drop_waypoint {
                                mgr.log_acc(
                                    &acc.id,
                                    &acc.username,
                                    "system",
                                    format!(
                                        "🌀 [{}]: đã qua cổng ngược — đi tới điểm nhảy ({:.2}, {:.2}, {:.2}) trước khi nhảy xuống bãi mine...",
                                        map_cfg.name, pre_drop.x, pre_drop.y, pre_drop.z
                                    ),
                                );
                                let pre_label = format!("điểm nhảy {}", map_cfg.name);
                                let _ = navigate_to_coord_opts(
                                    &bot,
                                    &mgr,
                                    &rnr,
                                    session_id,
                                    pre_drop,
                                    1.5,
                                    &pre_label,
                                    false,
                                )
                                .await;
                                if !rnr.is_session_valid(&bot, session_id) {
                                    return;
                                }
                                let after_p = bot.position();
                                let rem_horiz = ((after_p.x - pre_drop.x).powi(2)
                                    + (after_p.z - pre_drop.z).powi(2))
                                .sqrt();
                                let rem_dy = (after_p.y - pre_drop.y).abs();
                                if rem_horiz > 2.5 || rem_dy > 3.0 {
                                    let _ = navigate_to_coord_opts(
                                        &bot,
                                        &mgr,
                                        &rnr,
                                        session_id,
                                        pre_drop,
                                        1.5,
                                        &pre_label,
                                        true,
                                    )
                                    .await;
                                    if !rnr.is_session_valid(&bot, session_id) {
                                        return;
                                    }
                                }
                            }
                        }

                        let reached_mine = di_den_vi_tri_dao(&bot, &mgr, &rnr, session_id).await;
                        {
                            let mut rt = rnr.inner.lock();
                            if rt.session_id == session_id {
                                rt.dang_thuc_thi_vao_dao = false;
                            }
                        }
                        if !rnr.is_session_valid(&bot, session_id) {
                            return;
                        }
                        if !reached_mine {
                            let cur_p = bot.position();
                            let dest_c = effective_target_coord(&acc, &map_cfg);
                            let h_err = ((cur_p.x - dest_c.x).powi(2) + (cur_p.z - dest_c.z).powi(2)).sqrt();
                            let y_err = (cur_p.y - dest_c.y).abs();
                            if h_err > 3.0 || y_err > 3.5 {
                                rnr.set_phase("online");
                                mgr.emit_state();
                                return;
                            }
                        }

                        let already_sent = rnr.inner.lock().autoclick_sent;
                        if !rnr.is_session_valid(&bot, session_id) || already_sent {
                            return;
                        }

                        sleep(Duration::from_millis(150)).await;
                        execute_map_operation(bot, mgr, rnr, session_id, &acc, &map_cfg).await;
                    });
                }
            }
        }

        Event::Disconnect(reason) => {
            if runner.is_shutting_down() {
                runner.reset_connection_state("stopped");
                exit_client(&bot);
                manager.emit_state();
                return Ok(());
            }

            if let Some(ref r) = reason {
                let msg = r.to_string();
                runner.inner.lock().last_error = Some(msg.clone());
                manager.log_acc(&runner.account_id, &username, "error", format!("BI KICK: {msg}"));
                manager.log_acc(&runner.account_id, &username, "warn", format!("MAT KET NOI: {msg}"));
            } else {
                manager.log_acc(&runner.account_id, &username, "warn", "MAT KET NOI: disconnected");
            }

            let delay = manager.get_settings().reconnect_delay_ms / 1000;
            runner.reset_connection_state("reconnecting");
            manager.emit_state();
            manager.log_acc(
                &runner.account_id,
                &username,
                "warn",
                format!("Reconnect sau {delay}s — tự động đăng nhập và vào lại cụm..."),
            );
        }

        Event::Tick => {
            apply_vanilla_water_shift_dive_tick(&bot);
        }

        _ => {}
    }

    Ok(())
}
