//! 玩家坐标 + 主世界/下界坐标换算（0.12.0 从 coords.hmod 并进来）。
//!
//! 数据来自客户端已经同步的 Tab 列表和实体位置，不写世界数据：
//!   · Tab 列表里的每个在线玩家 → `host.player(uuid)` → 实体位置 → 名字 + X/Y/Z；
//!   · 自己每 tick 读一次位置和当前维度（`host.dimension()`），在主世界时给出
//!     除以 8 的下界对应坐标，在下界时给出乘以 8 的主世界对应坐标。
//!
//! 渲染钩子里只读缓存，所有宿主调用都在 tick 里做。
//!
//! 0.12.6：远处玩家坐标同步。客户端只能看到服务端同步过来的实体，远处的玩家
//! 根本没有实体句柄，位置读不到。所以改由「装了本模组的服务端」每 0.5 秒把
//! 所有在线玩家的名字 / UUID / 坐标 / 维度打包，通过一条可选的原版自定义载荷
//! 通道（`easy_pve:coords`，服务端→客户端，原版客户端会直接忽略）发给每个在线
//! 玩家；客户端在 `client_packet` 钩子里收下这个快照，坐标列表改用它，就能显示
//! 全服玩家的坐标（包括别的维度）。服务端没装本模组（或旧版本）时收不到快照，
//! 自动退回原来的「Tab 列表 + 附近实体位置」逻辑，不会报错也不会变空。

use std::sync::{LazyLock, Mutex};
use std::sync::atomic::{AtomicU32, Ordering};

use mod_api::{
    ClientHost, ClientPacketEvent, GuiRenderPostEvent, PayloadBytes, PayloadId, Registrar,
    ServerHost, SettingSpec, ServerTickEvent,
};

use crate::chest;

/// 多久刷新一次玩家坐标（tick）。
const REFRESH_EVERY: u32 = 10;
/// 除自己外最多列几个人的上下限与默认值（0.12.4 起做成「坐标列表人数」可调）。
pub(crate) const COORDMAX_MIN: f64 = 1.0;
pub(crate) const COORDMAX_MAX: f64 = 32.0;
const COORDMAX_DEFAULT: f64 = 7.0;
/// 行距，和雷达/敌对/群系保持同一套。
const LINE_H: f32 = 10.0;
const COLOR_HEAD: u32 = 0xFF_9A_E6FF;
const COLOR_ROW: u32 = 0xFF_E8_E8E8;
/// 主世界 → 下界：金黄。
const COLOR_TO_NETHER: u32 = 0xFFFF_D24A;
/// 下界 → 主世界：亮紫。
const COLOR_TO_OVERWORLD: u32 = 0xFF_C8_8AFF;

/// 0.12.6：服务端同步用的原版自定义载荷通道（可选通道：对端没装本模组时服务端
/// 发送会得到 UnsupportedPeer / 被忽略，客户端收不到就自动走附近实体回退）。
const CHANNEL: &str = "easy_pve:coords";
/// 载荷协议版本；字段布局变了就加 1，旧客户端认不出的版本直接忽略。
const WIRE_VERSION: u8 = 1;
/// 服务端多久广播一次全部在线玩家坐标（服务端 tick，20 tick = 1 秒）。
const SERVER_SEND_EVERY: u32 = 10;
/// 客户端多久没收到快照就认为服务端不再同步（客户端 tick，100 tick = 5 秒）。
const SYNC_STALE_TICKS: u32 = 100;
/// 一个快照最多接受多少个玩家（防止坏包/异常大数据）。
const MAX_SYNCED: usize = 128;

#[derive(Clone)]
struct Entry {
    /// 服务端同步来时有值，本地附近实体回退时为 0。
    uuid: u128,
    name: String,
    pos: Option<[f64; 3]>,
    /// 0.12.6：服务端同步来的维度：0 主世界 / 1 下界 / 2 其他；本地回退为 None。
    dim: Option<u8>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Dim {
    Overworld,
    Nether,
    Other,
}

static ROWS: LazyLock<Mutex<Vec<Entry>>> = LazyLock::new(|| Mutex::new(Vec::new()));
static SELF: Mutex<Option<([f64; 3], Dim)>> = Mutex::new(None);

/// 客户端收到的最新一份服务端快照 + 收到时的客户端 tick。
struct SyncSnap {
    at_tick: u32,
    rows: Vec<Entry>,
}
static SYNC: LazyLock<Mutex<Option<SyncSnap>>> = LazyLock::new(|| Mutex::new(None));
/// 服务端自己的 tick 计数（只用于控制广播频率）。
static SERVER_TICKS: AtomicU32 = AtomicU32::new(0);

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub fn register(r: &mut dyn Registrar) {
    let _ = r.register_setting(
        SettingSpec::toggle("coords", "玩家坐标列表", false)
            .tooltip("屏幕左侧列出在线玩家（Tab 列表）的名字和 X / Y / Z 坐标，纯客户端显示。"),
    );
    let _ = r.register_setting(
        SettingSpec::range(
            "coordmax",
            "坐标列表人数",
            COORDMAX_MIN,
            COORDMAX_MAX,
            1.0,
            COORDMAX_DEFAULT,
        )
        .tooltip("玩家坐标列表里除自己外最多列几个在线玩家（1～32，默认 7）。人调多了左上角会变长，列表太长时「参数」按钮会自动下移让位。"),
    );
    let _ = r.register_setting(
        SettingSpec::toggle("coordconv", "主世界/下界坐标换算", false)
            .tooltip("显示自己当前的坐标，并换算成对应维度：主世界 → 下界除以 8，下界 → 主世界乘以 8；其他维度的玩家坐标后面也会带上换算结果。"),
    );
    // 0.12.6：声明原版自定义载荷通道。服务端用它广播全服玩家坐标，客户端在
    // `client_packet` 钩子里收。纯 raw 通道，不要求对端也声明，原版客户端会忽略。
    let mut payloads = r.payload_handlers();
    payloads
        .registrar("1")
        .play_raw(PayloadId(CHANNEL.to_string()), None);
}

/// 服务端每 tick：每 10 tick 把全部在线玩家的坐标广播给所有在线玩家。
pub fn server_tick(host: &mut dyn ServerHost, _event: &mut ServerTickEvent<'_>) {
    let n = SERVER_TICKS.fetch_add(1, Ordering::Relaxed) + 1;
    if n == 1 || n % SERVER_SEND_EVERY == 0 {
        send_positions(host);
    }
}

fn encode(rows: &[Entry]) -> Vec<u8> {
    let count = rows.len().min(MAX_SYNCED);
    let mut out = Vec::with_capacity(3 + count * 52);
    out.push(WIRE_VERSION);
    out.extend_from_slice(&(count as u16).to_le_bytes());
    for row in rows.iter().take(count) {
        out.extend_from_slice(&row.uuid.to_le_bytes());
        let name = row.name.as_bytes();
        // 与 decode 的 64 字节上限一致，按 UTF-8 字符边界截断，绝不切坏半个汉字。
        let mut nlen = 0usize;
        for ch in row.name.chars() {
            let l = ch.len_utf8();
            if nlen + l > 64 {
                break;
            }
            nlen += l;
        }
        out.extend_from_slice(&(nlen as u16).to_le_bytes());
        out.extend_from_slice(&name[..nlen]);
        let [x, y, z] = row.pos.unwrap_or([0.0; 3]);
        out.extend_from_slice(&x.to_le_bytes());
        out.extend_from_slice(&y.to_le_bytes());
        out.extend_from_slice(&z.to_le_bytes());
        out.push(row.dim.unwrap_or(2));
    }
    out
}

fn decode(data: &[u8]) -> Option<Vec<Entry>> {
    if data.len() < 3 || data[0] != WIRE_VERSION {
        return None;
    }
    let count = u16::from_le_bytes([data[1], data[2]]) as usize;
    if count > MAX_SYNCED {
        return None;
    }
    let mut at = 3usize;
    let mut rows = Vec::with_capacity(count);
    for _ in 0..count {
        if at + 18 > data.len() {
            return None;
        }
        let uuid = u128::from_le_bytes(data[at..at + 16].try_into().ok()?);
        at += 16;
        let nlen = u16::from_le_bytes([data[at], data[at + 1]]) as usize;
        at += 2;
        if nlen > 64 || at + nlen + 25 > data.len() {
            return None;
        }
        let name = String::from_utf8(data[at..at + nlen].to_vec()).ok()?;
        at += nlen;
        let mut coord = [0.0f64; 3];
        for c in &mut coord {
            *c = f64::from_le_bytes(data[at..at + 8].try_into().ok()?);
            at += 8;
        }
        let dim = data[at];
        at += 1;
        rows.push(Entry {
            uuid,
            name,
            pos: Some(coord),
            dim: Some(dim),
        });
    }
    Some(rows)
}

/// 客户端收到服务端发来的任意载荷时调用：只认 `easy_pve:coords` 通道，解码后存快照。
pub fn client_packet(_host: &mut dyn ClientHost, event: &mut ClientPacketEvent<'_>) {
    if !chest::cfg().coords { return; }
    let Some(payload) = &event.packet.custom_payload else {
        return;
    };
    if payload.channel != CHANNEL {
        return;
    }
    let Some(rows) = decode(&payload.data) else {
        return;
    };
    *lock(&SYNC) = Some(SyncSnap {
        at_tick: chest::ticks(),
        rows,
    });
}

/// 服务端：读取全服在线玩家（跨维度，`server_players` 不包含假人/离线），打包后逐个发送。
fn send_positions(host: &mut dyn ServerHost) {
    let players = host.players().server_players();
    if players.is_empty() {
        return;
    }
    let mut snapshot: Vec<Entry> = Vec::with_capacity(players.len());
    for &player in &players {
        let Some(pos) = player.entity().position(host) else {
            continue;
        };
        let name = player.name(host).unwrap_or_default();
        let dim = match player.dimension(host).map(|d| d.to_string()).as_deref() {
            Some("minecraft:overworld") => 0,
            Some("minecraft:the_nether") => 1,
            _ => 2,
        };
        snapshot.push(Entry {
            uuid: player.uuid(),
            name,
            pos: Some(pos),
            dim: Some(dim),
        });
    }
    if snapshot.is_empty() {
        return;
    }
    let id = PayloadId(CHANNEL.to_string());
    let bytes = PayloadBytes(encode(&snapshot));
    for player in players {
        // 对端没装本模组时返回 UnsupportedPeer / 失败，忽略即可：对方看不到同步列表。
        let _ = player.send_payload(host, &id, bytes.clone());
    }
}

/// 每个客户端 tick：刷新玩家坐标（每 10 tick 一次）和「自己的位置 + 维度」。
pub fn tick(host: &mut dyn ClientHost) {
    let ticks = chest::ticks();
    let cfg = chest::cfg();
    if ticks == 0 || (!cfg.coords && !cfg.conv) {
        lock(&ROWS).clear();
        *lock(&SELF) = None;
        *lock(&SYNC) = None;
        return;
    }
    // 服务端停止同步（关服/换服/退到没装模组的服）后，快照过期就退回本地附近实体读取。
    {
        let mut sync = lock(&SYNC);
        if sync
            .as_ref()
            .is_some_and(|snap| ticks.saturating_sub(snap.at_tick) > SYNC_STALE_TICKS)
        {
            *sync = None;
        }
    }
    if cfg.coords && (ticks == 1 || ticks % REFRESH_EVERY == 0) {
        read_players(host);
    }
    if let Some(player) = host.local_player()
        && let Some(pos) = player.entity().position(host)
    {
        let dim = match host.dimension() {
            "minecraft:overworld" => Dim::Overworld,
            "minecraft:the_nether" => Dim::Nether,
            _ => Dim::Other,
        };
        *lock(&SELF) = Some((pos, dim));
    }
}

fn read_players(host: &dyn ClientHost) {
    // 0.12.1：自己的坐标由下面那条「你 … → 下界/主世界 …」换算行显示，
    // 列表里不再重复列自己一次。
    let me = host.local_player().map(|p| p.uuid()).unwrap_or(0);
    let max_rows = chest::cfg().coordmax.clamp(1, COORDMAX_MAX as usize);
    // 0.12.6：优先用服务端同步来的全服快照（能显示远处/其他维度的玩家）。
    if let Some(snapshot) = lock(&SYNC).as_ref().map(|s| s.rows.clone()) {
        let rows: Vec<Entry> = snapshot
            .into_iter()
            .filter(|entry| entry.uuid != me)
            .take(max_rows)
            .collect();
        *lock(&ROWS) = rows;
        return;
    }
    // 回退：服务端没装本模组时，只有附近已同步实体的玩家能读到位置，远处显示 "-"。
    let Some(list) = host.client_session().client_tab_list() else {
        return;
    };
    let mut rows: Vec<Entry> = Vec::new();
    for entry in list.entries.iter() {
        if entry.uuid == me {
            continue;
        }
        if rows.len() >= max_rows {
            break;
        }
        let pos = host
            .player(entry.uuid)
            .and_then(|p| p.entity().position(host));
        rows.push(Entry {
            uuid: entry.uuid,
            name: entry.name.clone(),
            pos,
            dim: None,
        });
    }
    *lock(&ROWS) = rows;
}

fn short_name(name: &str) -> String {
    let trimmed: String = name.chars().take(14).collect();
    if trimmed.chars().count() < name.chars().count() {
        format!("{trimmed}…")
    } else {
        trimmed
    }
}

fn fx(v: f64) -> i64 {
    v.floor() as i64
}

/// 左侧（接在玩家雷达/敌对/群系下面）：一行自己的坐标（带跨维度换算）+ 其他在线玩家坐标。
///
/// 0.12.1：改成紧凑版 —— 原来「玩家坐标」标题 + 自己一行 + 换算一行 + 最多 12 个玩家，
/// 在手机屏幕上会把左上角撑得很长，和别的文字/「参数」按钮叠在一起。
/// 现在自己的坐标和换算合并成一行，列表里去掉自己，最多再列 7 个其他人。
pub fn hud(_host: &dyn ClientHost, event: &mut GuiRenderPostEvent<'_>) {
    if event.gui_hidden || chest::ticks() == 0 {
        return;
    }
    let cfg = chest::cfg();
    if !cfg.coords && !cfg.conv {
        return;
    }
    let size = event.batch.size();
    if size[0] < 60.0 || size[1] < 40.0 {
        return;
    }
    let x = 4.0f32;
    let mut y = crate::players::hud_bottom().max(4.0) + 2.0;
    let mut drew = false;

    // 第一行：自己的坐标；换算开着且在主世界/下界时一并带上对应维度坐标。
    if let Some(([px, py, pz], dim)) = *lock(&SELF) {
        let (text, color) = if cfg.conv {
            match dim {
                Dim::Overworld => (
                    format!(
                        "坐标 你 {} / {} / {} → 下界 {} / {} / {}",
                        fx(px),
                        fx(py),
                        fx(pz),
                        fx(px / 8.0),
                        fx(py),
                        fx(pz / 8.0)
                    ),
                    COLOR_TO_NETHER,
                ),
                Dim::Nether => (
                    format!(
                        "坐标 你 {} / {} / {} → 主世界 {} / {} / {}",
                        fx(px),
                        fx(py),
                        fx(pz),
                        fx(px * 8.0),
                        fx(py),
                        fx(pz * 8.0)
                    ),
                    COLOR_TO_OVERWORLD,
                ),
                Dim::Other => (
                    format!("坐标 你 {} / {} / {}", fx(px), fx(py), fx(pz)),
                    COLOR_HEAD,
                ),
            }
        } else {
            (
                format!("坐标 你 {} / {} / {}", fx(px), fx(py), fx(pz)),
                COLOR_HEAD,
            )
        };
        event.batch.text(&text, [x, y], color, true);
        y += LINE_H;
        drew = true;
    }

    if cfg.coords {
        let rows = lock(&ROWS).clone();
        if !rows.is_empty() {
            if !drew {
                event.batch.text("玩家坐标", [x, y], COLOR_HEAD, true);
                y += LINE_H;
            }
            let self_dim = lock(&SELF).map(|s| s.1);
            for entry in &rows {
                let text = match entry.pos {
                    Some([px, py, pz]) => {
                        let mut text = format!(
                            "{}  {} / {} / {}",
                            short_name(&entry.name),
                            fx(px),
                            fx(py),
                            fx(pz)
                        );
                        // 服务端同步时带上的维度：和自己在不同维度就标出来，并按换算开关给出对应坐标。
                        if let Some(d) = entry.dim
                            && let Some(my_dim) = self_dim
                        {
                            let different = !matches!(
                                (d, my_dim),
                                (0, Dim::Overworld) | (1, Dim::Nether)
                            );
                            if different {
                                match d {
                                    0 => {
                                        text.push_str(" [主世界]");
                                        if cfg.conv && my_dim == Dim::Nether {
                                            text.push_str(&format!(
                                                " → 下界 {} / {} / {}",
                                                fx(px / 8.0),
                                                fx(py),
                                                fx(pz / 8.0)
                                            ));
                                        }
                                    }
                                    1 => {
                                        text.push_str(" [下界]");
                                        if cfg.conv && my_dim == Dim::Overworld {
                                            text.push_str(&format!(
                                                " → 主世界 {} / {} / {}",
                                                fx(px * 8.0),
                                                fx(py),
                                                fx(pz * 8.0)
                                            ));
                                        }
                                    }
                                    _ => text.push_str(" [其他维度]"),
                                }
                            }
                        }
                        text
                    }
                    None => format!("{}  -", short_name(&entry.name)),
                };
                event.batch.text(&text, [x, y], COLOR_ROW, true);
                y += LINE_H;
            }
            drew = true;
        }
    }

    if drew {
        crate::players::set_hud_bottom(y);
    }
}
