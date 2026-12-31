//! 0.14.4：掉落物名称显示 + 可开关的掉落物高亮/穿墙描边。
//!
//! 名称：服务端每 0.5 秒把每个玩家附近 48 格内、最多 48 个掉落物的完整 ItemStack
//! （物品 NBT，含附魔/改名/组件）通过 `easy_pve:drops` 原生载荷发过来；客户端还原
//! ItemStack 后用 `hover_name` 取名字、用 `ItemResource::tooltip` 读取游戏提示框
//! 第一条文字的颜色作为名称颜色（不自己定义颜色；附魔/稀有度/改名颜色都按游戏内
//! 提示框的样式来）。名称只画白字/彩色文字带阴影、无背景；靠近到设定距离内才显示，
//! 打开任意界面时隐藏。
//!
//! 高亮穿墙：打开后通过 `entity_outline` 给掉落物设原版发光描边 —— 引擎的发光
//! 轮廓不带深度测试，直接描出物品真实轮廓，隔墙也能看到（不画方块框）。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

use mod_api::wire::{Reader, Writer};
use mod_api::{
    ClientHost, ClientPacketEvent, EntityOutlineEvent, GuiRenderPostEvent, Identifier,
    ItemResource, ItemStack, PayloadBytes, PayloadId, Registrar, ServerHost, ServerTickEvent,
    SettingSpec, Tag, Text, TooltipElement,
};

use crate::chest;

const CHANNEL: &str = "easy_pve:drops";
const WIRE_VERSION: u8 = 4;
const SERVER_SEND_EVERY: u32 = 10;
const SYNC_STALE_TICKS: u32 = 100;
/// 服务端每个玩家最多同步多少个掉落物。
const MAX_SYNCED: usize = 48;
/// 客户端最多画多少个（按距离近到远）。
const MAX_SHOWN: usize = 32;
/// 服务端扫描附近掉落物的半径（格）。
const DROP_RANGE: f64 = 48.0;
/// 掉落物名称显示距离（格）：原版滑块可调，默认只显示靠近的掉落物。
pub(crate) const DROP_DIST_MIN: f64 = 4.0;
pub(crate) const DROP_DIST_MAX: f64 = 24.0;
pub(crate) const DROP_DIST_DEFAULT: f64 = 8.0;
const MAX_ID_LEN: usize = 96;
/// 单件掉落物 NBT 的字节上限：超出就不带 NBT，客户端退回按物品 id 还原（无组件）。
const MAX_NBT_BYTES: usize = 768;
const WHITE: u32 = 0xFFFF_FFFFu32;
const GLOW: u32 = 0x00FFD24A;

/// (实体 id, 物品 id, 数量, 物品 NBT 的 Wire 编码；空 = 无 NBT)
type RawDrop = (u32, String, u32, Vec<u8>);

struct DropEntry {
    id: u32,
    lo: [f64; 3],
    hi: [f64; 3],
    label: String,
    color: u32,
}

static SERVER_TICKS: AtomicU32 = AtomicU32::new(0);
static RAW: LazyLock<Mutex<Vec<RawDrop>>> = LazyLock::new(|| Mutex::new(Vec::new()));
static RAW_AT: AtomicU32 = AtomicU32::new(0);
static RAW_REV: AtomicU64 = AtomicU64::new(0);
static ITEMS: LazyLock<Mutex<Vec<DropEntry>>> = LazyLock::new(|| Mutex::new(Vec::new()));
static RESOLVED_REV: AtomicU64 = AtomicU64::new(0);
/// 当前跟踪的掉落物实体 id，供 `entity_outline` 判断要不要上发光。
static IDS: LazyLock<Mutex<HashSet<u32>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub fn register(r: &mut dyn Registrar) {
    let _ = r.register_setting(
        SettingSpec::toggle("dropnames", "显示掉落物名称", false)
            .tooltip("在附近掉落物上方显示物品名称与数量（如 泥土 x16），白字带阴影、无背景；颜色直接取游戏内物品提示框的名称颜色（含稀有度、附魔和自定义改名颜色）。只在靠近到「掉落物名称距离」以内显示，打开背包等界面时隐藏。单人或服务端同装本模组时生效。"),
    );
    let _ = r.register_setting(
        SettingSpec::range(
            "dropdist",
            "掉落物名称距离（格）",
            DROP_DIST_MIN,
            DROP_DIST_MAX,
            1.0,
            DROP_DIST_DEFAULT,
        )
        .tooltip("只显示离自己这么近的掉落物名称（4–24 格，默认 8 格）；1 格一个档位。"),
    );
    let _ = r.register_setting(
        SettingSpec::toggle("drophl", "掉落物高亮穿墙", false)
            .tooltip("给附近掉落物加原版发光描边：直接描出物品真实轮廓，且隔墙也能看到（不画方块框）。"),
    );
    let mut payloads = r.payload_handlers();
    let mut registrar = payloads.registrar("1");
    registrar.play_raw(PayloadId(CHANNEL.to_string()), None);
}

fn clear_client() {
    lock(&RAW).clear();
    lock(&ITEMS).clear();
    lock(&IDS).clear();
    RAW_REV.store(0, Ordering::Relaxed);
    RESOLVED_REV.store(0, Ordering::Relaxed);
    RAW_AT.store(0, Ordering::Relaxed);
}

// ---------------------------------------------------------------- 服务端广播

fn encode(rows: &[RawDrop]) -> Vec<u8> {
    let count = rows.len().min(MAX_SYNCED);
    let mut out = Vec::with_capacity(3 + count * 64);
    out.push(WIRE_VERSION);
    out.extend_from_slice(&(count as u16).to_le_bytes());
    for (id, item_id, n, nbt) in rows.iter().take(count) {
        out.extend_from_slice(&id.to_le_bytes());
        let bytes = item_id.as_bytes();
        let mut len = bytes.len().min(MAX_ID_LEN);
        while len > 0 && !item_id.is_char_boundary(len) {
            len -= 1;
        }
        out.extend_from_slice(&(len as u16).to_le_bytes());
        out.extend_from_slice(&bytes[..len]);
        out.extend_from_slice(&n.to_le_bytes());
        let nbt = nbt.as_slice();
        let nlen = nbt.len().min(MAX_NBT_BYTES);
        out.extend_from_slice(&(nlen as u16).to_le_bytes());
        out.extend_from_slice(&nbt[..nlen]);
    }
    out
}

fn decode(data: &[u8]) -> Option<Vec<RawDrop>> {
    if data.len() < 3 || data[0] != WIRE_VERSION {
        return None;
    }
    let count = u16::from_le_bytes([data[1], data[2]]) as usize;
    if count > MAX_SYNCED {
        return None;
    }
    let mut at = 3usize;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        if at + 4 > data.len() {
            return None;
        }
        let id = u32::from_le_bytes(data[at..at + 4].try_into().ok()?);
        at += 4;
        if at + 2 > data.len() {
            return None;
        }
        let len = u16::from_le_bytes([data[at], data[at + 1]]) as usize;
        at += 2;
        if len == 0 || len > MAX_ID_LEN || at + len + 6 > data.len() {
            return None;
        }
        let item_id = String::from_utf8(data[at..at + len].to_vec()).ok()?;
        at += len;
        let n = u32::from_le_bytes(data[at..at + 4].try_into().ok()?);
        at += 4;
        let nlen = u16::from_le_bytes([data[at], data[at + 1]]) as usize;
        at += 2;
        if n == 0 || nlen > MAX_NBT_BYTES || at + nlen > data.len() {
            return None;
        }
        let nbt = data[at..at + nlen].to_vec();
        at += nlen;
        out.push((id, item_id, n, nbt));
    }
    Some(out)
}

fn encode_stack_nbt(host: &dyn ServerHost, stack: &ItemStack) -> Vec<u8> {
    let Some(compound) = stack.to_nbt(host) else {
        return Vec::new();
    };
    let mut writer = Writer::new();
    writer.limit(MAX_NBT_BYTES);
    writer.put(&Tag::Compound(compound));
    if writer.error().is_some() {
        return Vec::new();
    }
    writer.into_bytes()
}

pub fn server_tick(host: &mut dyn ServerHost, _event: &mut ServerTickEvent<'_>) {
    let n = SERVER_TICKS.fetch_add(1, Ordering::Relaxed) + 1;
    if n != 1 && n % SERVER_SEND_EVERY != 0 {
        return;
    }
    let players = host.players().server_players();
    if players.is_empty() {
        return;
    }
    let pid = PayloadId(CHANNEL.to_string());
    for &player in &players {
        let Some(center) = player.entity().position(host) else {
            continue;
        };
        let Some(level) = player.level(host) else {
            continue;
        };
        let min = [
            center[0] - DROP_RANGE,
            center[1] - DROP_RANGE,
            center[2] - DROP_RANGE,
        ];
        let max = [
            center[0] + DROP_RANGE,
            center[1] + DROP_RANGE,
            center[2] + DROP_RANGE,
        ];
        let Some(entities) = level.entities_in(host, min, max) else {
            continue;
        };
        let mut rows: Vec<(f64, RawDrop)> = Vec::new();
        for entity in entities {
            let Some(item) = host.item_entity(entity) else {
                continue;
            };
            let Some(stack) = item.stack(host) else {
                continue;
            };
            let count = stack.count();
            if count == 0 {
                continue;
            }
            let item_id = stack.item().id(host);
            if item_id.is_empty() {
                continue;
            }
            let nbt = encode_stack_nbt(&*host, &stack);
            let dist = entity
                .position(host)
                .map(|p| {
                    let dx = p[0] - center[0];
                    let dy = p[1] - center[1];
                    let dz = p[2] - center[2];
                    dx * dx + dy * dy + dz * dz
                })
                .unwrap_or(f64::MAX);
            rows.push((dist, (entity.id(), item_id, count, nbt)));
        }
        rows.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        rows.truncate(MAX_SYNCED);
        let payload: Vec<RawDrop> = rows.into_iter().map(|(_, row)| row).collect();
        let bytes = PayloadBytes(encode(&payload));
        let _ = player.send_payload(host, &pid, bytes.clone());
    }
}

// ---------------------------------------------------------------- 客户端

pub fn client_packet(_host: &mut dyn ClientHost, event: &mut ClientPacketEvent<'_>) {
    let cfg = chest::cfg();
    if !cfg.dropnames && !cfg.drophl { return; }
    let Some(payload) = &event.packet.custom_payload else {
        return;
    };
    if payload.channel != CHANNEL {
        return;
    }
    if let Some(rows) = decode(&payload.data) {
        *lock(&RAW) = rows;
        RAW_AT.store(chest::ticks(), Ordering::Relaxed);
        RAW_REV.fetch_add(1, Ordering::Relaxed);
    }
}

fn entity_box(host: &dyn ClientHost, entity: mod_api::EntityRef) -> Option<([f64; 3], [f64; 3])> {
    if let Some([lo, hi]) = entity.bounding_box(host) {
        return Some((lo, hi));
    }
    let pos = entity.position(host)?;
    let half = 0.125;
    Some((
        [pos[0] - half, pos[1], pos[2] - half],
        [pos[0] + half, pos[1] + 0.25, pos[2] + half],
    ))
}

fn plain_stack(host: &dyn ClientHost, item_id: &str, count: u32) -> Option<ItemStack> {
    let ident = Identifier::parse(item_id).ok()?;
    let key = host.item_key(&ident)?;
    ItemStack::new(key, count)
}

fn restore_stack(host: &dyn ClientHost, item_id: &str, count: u32, nbt: &[u8]) -> Option<ItemStack> {
    if !nbt.is_empty() {
        let mut reader = Reader::new(nbt);
        if let Ok(Tag::Compound(compound)) = reader.take::<Tag>()
            && reader.rest().is_empty()
            && let Some(stack) = ItemStack::from_nbt(host, &compound)
        {
            return Some(stack);
        }
    }
    plain_stack(host, item_id, count)
}

fn hex_or_named_color(name: &str) -> Option<u32> {
    let lower = name.trim().to_ascii_lowercase();
    if let Some(hex) = lower.strip_prefix('#') {
        if hex.len() == 6 {
            let rgb = u32::from_str_radix(hex, 16).ok()?;
            return Some(0xFF00_0000 | rgb);
        }
        return None;
    }
    Some(match lower.as_str() {
        "black" => 0xFF00_0000,
        "dark_blue" => 0xFF00_00AA,
        "dark_green" => 0xFF00_AA00,
        "dark_aqua" => 0xFF00_AAAA,
        "dark_red" => 0xFFAA_0000,
        "dark_purple" => 0xFFAA_00AA,
        "gold" => 0xFFFF_AA00,
        "gray" => 0xFFAA_AAAA,
        "dark_gray" => 0xFF55_5555,
        "blue" => 0xFF55_55FF,
        "green" => 0xFF55_FF55,
        "aqua" => 0xFF55_FFFF,
        "red" => 0xFFFF_5555,
        "light_purple" => 0xFFFF_55FF,
        "yellow" => 0xFFFF_FF55,
        "white" => 0xFFFF_FFFF,
        _ => return None,
    })
}

/// 从游戏返回的 Text 组件树里找第一个显式颜色（自定义名称/物品名组件的颜色）。
fn text_style_color(text: &Text) -> Option<u32> {
    if let Some(color) = text.style.color.as_deref().and_then(hex_or_named_color) {
        return Some(color);
    }
    text.children.iter().find_map(text_style_color)
}

/// 直接读取游戏内物品提示框第一条文字的颜色：
/// `TooltipElement::Text` 的 `color` 是游戏算出的稀有度/附魔颜色（RGBA 打包），
/// 若为 `u32::MAX` 则看 Text 组件样式里的显式颜色（如自定义改名的颜色）。
fn game_name_color(host: &dyn ClientHost, stack: &ItemStack) -> u32 {
    let Some(elements) = ItemResource::of(stack).tooltip(host, false, false) else {
        return WHITE;
    };
    for element in elements {
        if let TooltipElement::Text(text, color) = element {
            if let Some(style_color) = text_style_color(&text) {
                return style_color;
            }
            if color != u32::MAX {
                // tooltip 颜色按 rgba 打包：a<<24 | b<<16 | g<<8 | r，转成画文字用的 ARGB。
                let a = (color >> 24) & 0xFF;
                let b = (color >> 16) & 0xFF;
                let g = (color >> 8) & 0xFF;
                let r = color & 0xFF;
                return (a << 24) | (r << 16) | (g << 8) | b;
            }
            return WHITE;
        }
    }
    WHITE
}

pub fn tick(host: &mut dyn ClientHost) {
    let ticks = chest::ticks();
    let cfg = chest::cfg();
    if ticks == 0 || (!cfg.dropnames && !cfg.drophl) {
        clear_client();
        return;
    }
    let at = RAW_AT.load(Ordering::Relaxed);
    if at != 0 && ticks.saturating_sub(at) > SYNC_STALE_TICKS {
        clear_client();
    }

    let rev = RAW_REV.load(Ordering::Relaxed);
    if rev != RESOLVED_REV.load(Ordering::Relaxed) {
        let raw = lock(&RAW).clone();
        let mut list = Vec::with_capacity(raw.len());
        let mut ids = HashSet::with_capacity(raw.len());
        let mut color_cache: HashMap<Vec<u8>, u32> = HashMap::new();
        for (id, item_id, count, nbt) in raw {
            let Some(stack) = restore_stack(&*host, &item_id, count, &nbt) else {
                continue;
            };
            let Some(entity) = host.entity(id) else {
                continue;
            };
            let Some((lo, hi)) = entity_box(&*host, entity) else {
                continue;
            };
            let name = host.hover_name(&stack);
            if name.is_empty() {
                continue;
            }
            let count = stack.count();
            let label = if count > 1 {
                format!("{name} x{count}")
            } else {
                name
            };
            let cache_key = if nbt.is_empty() {
                item_id.into_bytes()
            } else {
                nbt
            };
            let color = *color_cache
                .entry(cache_key)
                .or_insert_with(|| game_name_color(&*host, &stack));
            ids.insert(id);
            list.push(DropEntry {
                id,
                lo,
                hi,
                label,
                color,
            });
        }
        *lock(&ITEMS) = list;
        *lock(&IDS) = ids;
        RESOLVED_REV.store(rev, Ordering::Relaxed);
    } else {
        let mut list = lock(&ITEMS);
        list.retain_mut(|entry| {
            let Some(entity) = host.entity(entry.id) else {
                return false;
            };
            match entity_box(&*host, entity) {
                Some((lo, hi)) => {
                    entry.lo = lo;
                    entry.hi = hi;
                    true
                }
                None => false,
            }
        });
        let mut ids = lock(&IDS);
        ids.clear();
        for entry in list.iter() {
            ids.insert(entry.id);
        }
    }
}

/// `entity_outline`：打开高亮穿墙后，给跟踪到的掉落物上原版发光。
pub fn outline(event: &mut EntityOutlineEvent<'_>) {
    if !chest::cfg().drophl {
        return;
    }
    if lock(&IDS).contains(&event.entity_id) {
        *event.outline = Some(GLOW);
    }
}

/// GUI 渲染后：在掉落物上方用游戏内名称颜色画纯文字名称 + 数量。
pub fn hud(host: &dyn ClientHost, event: &mut GuiRenderPostEvent<'_>) {
    if event.gui_hidden || chest::ticks() == 0 {
        return;
    }
    let cfg = chest::cfg();
    if !cfg.dropnames {
        return;
    }
    // 打开背包/箱子/聊天等任何界面时都不画，避免浮在界面上。
    if host.observed_screen_id().is_some() || host.mod_screen().is_some() {
        return;
    }
    let Some(camera) = host.camera() else {
        return;
    };
    let size = event.batch.size();
    if size[0] < 60.0 || size[1] < 40.0 {
        return;
    }
    let name_range = cfg.dropdist.clamp(DROP_DIST_MIN, DROP_DIST_MAX);
    let range2 = name_range * name_range;
    let list = lock(&ITEMS);
    let mut near: Vec<(f64, &DropEntry)> = list
        .iter()
        .filter_map(|entry| {
            let cx = (entry.lo[0] + entry.hi[0]) * 0.5;
            let cy = (entry.lo[1] + entry.hi[1]) * 0.5;
            let cz = (entry.lo[2] + entry.hi[2]) * 0.5;
            let dx = cx - camera.position[0];
            let dy = cy - camera.position[1];
            let dz = cz - camera.position[2];
            let d2 = dx * dx + dy * dy + dz * dz;
            if d2 > range2 {
                return None;
            }
            Some((d2, entry))
        })
        .collect();
    near.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    near.truncate(MAX_SHOWN);
    for (_, entry) in near {
        let cx = (entry.lo[0] + entry.hi[0]) * 0.5;
        let cz = (entry.lo[2] + entry.hi[2]) * 0.5;
        let anchor = [cx, entry.hi[1] + 0.35, cz];
        let Some(ndc) = host.project(anchor) else {
            continue;
        };
        let sx = (ndc[0] as f32 + 1.0) * 0.5 * size[0];
        let sy = (1.0 - ndc[1] as f32) * 0.5 * size[1];
        if sx < -20.0 || sx > size[0] + 20.0 || sy < -16.0 || sy > size[1] + 16.0 {
            continue;
        }
        // 只画文字：游戏内名称颜色带阴影、无背景；文字坐标由物品世界坐标逐帧投影，跟着物品走。
        let tw = event.batch.text_width(&entry.label);
        let px = (sx - tw * 0.5)
            .round()
            .clamp(2.0, (size[0] - tw - 2.0).max(2.0));
        let py = (sy - 12.0)
            .round()
            .clamp(2.0, (size[1] - 11.0).max(2.0));
        event
            .batch
            .text(&entry.label, [px, py], entry.color, true);
    }
}