//! 玩家雷达：把已经同步到本机的其他玩家用穿墙框点出来，左上角再列名字 + 距离 + 方位。
//!
//! 为什么不能像箱子那样“扫方块”：客户端没有“遍历全服玩家”的接口
//! （`level.entities_in` 在客户端只回自己，注释见 hooks/notes.rs）；
//! 能拿到的只有引擎已经同步到本机的实体句柄。
//!
//! 句柄从 `entity_entering_section` 来：客户端每写一次实体位置、跨过一个
//! 16×16×16 区段就通知一次，事件里带着 `EntityRef`。句柄拿到后每 tick 读一次
//! `position`（这是引擎自己的插值位置）就能一直跟住；句柄失效（玩家走远被
//! 服务器取消同步、退出、换维度）后读不到位置，按 `TTL` 自然掉线。
//!
//! 自己开的世界 / 自己装了 mod 的服务器上还有一条更直接的路：
//! `level.online_players` 直接给全服玩家（客户端上只会回自己，等于没有）。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex};

use mod_api::{
    ClientHost, EntityEnteringSectionEvent, EntityRef, GuiRenderPostEvent, HostSide, Registrar,
    SettingSpec, SubmitCustomGeometryEvent, WorldDepth, WorldLine,
};

use crate::chest;

/// 雷达距离（格）的上下限与默认值。
pub(crate) const PRANGE_MIN: f64 = 16.0;
pub(crate) const PRANGE_MAX: f64 = 256.0;
const PRANGE_DEFAULT: f64 = 128.0;
/// 多久读不到位置就当这个人不在附近了（tick，20 刻 = 1 秒）。
const TTL: u32 = 300;
/// 最多同时跟多少人。
const MAX_TRACKED: usize = 32;
/// 每 tick 最多为几个新实体查类型（查一次就记在 `KNOWN` 里）。
const KIND_BUDGET: usize = 8;
/// 待分类队列上限（一 tick 里跨区段的实体可能很多，超了下一 tick 还有）。
const PENDING_MAX: usize = 256;
/// 每帧最多画几个玩家框（12 条线一个）。
const MAX_BOXES: usize = 32;
/// 框往外撑一点点，免得和方块面打架。
const INFLATE: f64 = 0.006;
/// 位置多久没更新就算“上次看到的”，颜色变暗。
const STALE_TICKS: u32 = 60;
const COLOR: u32 = 0xFFFF_3B5Cu32;
const COLOR_STALE: u32 = 0xFF_A0_3A4Au32;
const COLOR_HUD: u32 = 0xFF_9A_E6FFu32;
const COLOR_NEAR: u32 = 0xFFFF_6B7Au32;
const COLOR_FAR: u32 = 0xFF_E8_E8E8u32;
/// 屏幕列表最多列几行。
const HUD_MAX: usize = 5;
/// 玩家身子宽（格）与高（格）。
const BODY: f64 = 0.6;
const HEIGHT: f64 = 1.8;
/// 每多少 tick 问一次全服玩家名单（服务端才有）。
const ONLINE_EVERY: u32 = 10;

#[derive(Clone)]
struct Tracked {
    id: u32,
    handle: EntityRef,
    /// 0.9.27：碰撞箱两个角（`entity_bounding_box`，客户端可读）。蹲下、游泳、
    /// 鞘翅飞行这些高度不同的姿态，框会跟着变，不再是固定 0.6×1.8。
    lo: [f64; 3],
    hi: [f64; 3],
    name: Option<String>,
    last: u32,
}

static TRACKED: LazyLock<Mutex<Vec<Tracked>>> = LazyLock::new(|| Mutex::new(Vec::new()));
/// `entity_entering_section` 里收到的句柄与位置，等到 tick 里再分类。
static PENDING: LazyLock<Mutex<Vec<(EntityRef, [f64; 3])>>> = LazyLock::new(|| Mutex::new(Vec::new()));
/// 实体 id 是不是玩家：类型查一次就记住（换世界时清空）。
static KNOWN: LazyLock<Mutex<HashMap<u32, bool>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
/// Tab 列表里的人数（在线人数）：在 tick 里读，HUD 只读这个数，免得每帧都去问。
static ONLINE: AtomicUsize = AtomicUsize::new(0);
/// 0.9.6：玩家名单画到第几行（像素），world HUD 接着往下画，免得两块文字叠在一起。
static HUD_BOTTOM: Mutex<f32> = Mutex::new(4.0);

pub(crate) fn hud_bottom() -> f32 {
    *lock(&HUD_BOTTOM)
}

/// 0.9.18：让后面的模块（敌对生物行）把这块往下推，群系那行才不会叠上来。
pub(crate) fn set_hud_bottom(value: f32) {
    *lock(&HUD_BOTTOM) = value;
}
/// 0.4.1 诊断：`entity_entering_section` 一共触发过几次（只算雷达开着的时候）。
static CROSSINGS: AtomicU32 = AtomicU32::new(0);
/// 0.4.1 诊断：自己的实体有没有也走过 `entity_entering_section`
/// （客户端对自己位置的写入走不走这条钩子，直接决定“别人”的句柄能不能进得来）。
static OWN_IN_SECTIONS: AtomicBool = AtomicBool::new(false);

fn lock<T>(mutex: &'static Mutex<T>) -> std::sync::MutexGuard<'static, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn clear() {
    lock(&TRACKED).clear();
    lock(&PENDING).clear();
    lock(&KNOWN).clear();
    ONLINE.store(0, Ordering::Relaxed);
    CROSSINGS.store(0, Ordering::Relaxed);
    OWN_IN_SECTIONS.store(false, Ordering::Relaxed);
}

pub fn register(r: &mut dyn Registrar) {
    let _ = r.register_setting(
        SettingSpec::toggle("players", "玩家雷达（穿墙）", false)
            .tooltip("把已经同步到本机的其他玩家框出来，左上角列出名字与距离。"),
    );
    let _ = r.register_setting(
        SettingSpec::range(
            "prange",
            "玩家雷达距离（格）",
            PRANGE_MIN,
            PRANGE_MAX,
            16.0,
            PRANGE_DEFAULT,
        )
        .tooltip("这个距离以外的玩家不画框也不列。引擎只同步视野附近的玩家。"),
    );
    // 0.4.1：附近没别的玩家时，靠这两项自己验证雷达有没有在工作。
    let _ = r.register_setting(
        SettingSpec::toggle("selftest", "雷达自检（把自己也框上）", false)
            .tooltip("打开后把自己也当成别人画框、列进左上角（按 F5 第三人称能看见自己身上的框）。用来验证画框与列表是否正常。"),
    );
}

/// `entity_entering_section`：客户端每写一次实体位置、跨过一个 16³ 区段就触发。
/// **这条钩子里只读这一格位置**——借出期间宿主只答这件事，别的读取会被拒。
pub fn entered(host: HostSide<'_>, event: &mut EntityEnteringSectionEvent) {
    let position = match host {
        HostSide::Client(h) => event.entity.position(h),
        HostSide::Server(h) => event.entity.position(h),
    };
    let Some(pos) = position else {
        return;
    };
    if pos[0].is_nan() || pos[1].is_nan() || pos[2].is_nan() {
        return;
    }

    let cfg = chest::cfg();
    if !cfg.players {
        return;
    }
    let mut pending = lock(&PENDING);
    if pending.len() < PENDING_MAX {
        pending.push((event.entity, pos));
    }
    drop(pending);
    CROSSINGS.fetch_add(1, Ordering::Relaxed);
}

/// 每个客户端 tick：分类新句柄、刷新老位置、掉线清理。
pub fn tick(host: &mut dyn ClientHost) {
    let ticks = chest::ticks();
    if ticks == 0 {
        return;
    }
    if ticks == 1 {
        // 进新世界：上一局的实体 id 全部作废。
        clear();
        return;
    }
    let cfg = chest::cfg();
    if !cfg.players {
        if ticks % 20 == 0 {
            clear();
        }
        return;
    }
    let Some(me) = host.local_player().map(|p| p.entity().id()) else {
        return;
    };

    // 0.4.1 自检：把自己也挂进跟踪表，用来验证「画框 + 列表 + 箭头」这段链路。
    // 附近没别的玩家时，这一段能不能显示，就说明渲染侧有没有问题。
    if cfg.selftest
        && let Some(player) = host.local_player()
        && let Some(pos) = player.entity().position(host)
    {
        let name = player.entity().name(host);
        upsert(me, player.entity(), host as &dyn ClientHost, pos, name, ticks);
    }

    // 1) 分类这一 tick 收到的新句柄：只认玩家，自己跳过。
    let pending: Vec<(EntityRef, [f64; 3])> = {
        let mut p = lock(&PENDING);
        std::mem::take(&mut *p)
    };
    let mut budget = KIND_BUDGET;
    for (handle, pos) in pending {
        let id = handle.id();
        if id == me {
            // 自己的位置写入会不会走这条钩子：这是判断「别人的句柄能不能进来」的关键。
            OWN_IN_SECTIONS.store(true, Ordering::Relaxed);
            continue;
        }
        let known = lock(&KNOWN).get(&id).copied();
        let is_player = match known {
            Some(v) => v,
            None => {
                if budget == 0 {
                    // 这一 tick 没配额了：不记住结论，下一次跨区段还会再遇到它。
                    continue;
                }
                budget -= 1;
                let is = handle
                    .kind(host)
                    .map(|kind| kind.id(host) == "minecraft:player")
                    .unwrap_or(false);
                let mut known = lock(&KNOWN);
                if known.len() < 1024 {
                    known.insert(id, is);
                }
                is
            }
        };
        if !is_player {
            continue;
        }
        let name = handle.name(host);
        upsert(id, handle, host as &dyn ClientHost, pos, name, ticks);
    }

    // 2) 刷新还在跟的人：位置是引擎自己的插值位置，读不到就是句柄失效了。
    // 0.9.4：轮转刷新 —— 每个月只读 1/3 的人（按 id 错开），把每 tick 的
    // 宿主调用压到 1/3。位置是引擎插值出来的，3 tick（150 ms）的差别看不出来，
    // 但慢机器上这几十次调用正是压垮钩子预算的那部分。
    {
        let mut tracked = lock(&TRACKED);
        tracked.retain_mut(|entry| {
            if ticks.wrapping_add(entry.id) % 3 != 0 {
                return ticks.wrapping_sub(entry.last) <= TTL;
            }
            match entry.handle.position(host) {
                Some(pos) => {
                    // 0.9.27：位置和碰撞箱一起刷（框画的是箱子，不是脚下那个点）。
                    let (lo, hi) = box_of(entry.handle, host, pos);
                    entry.lo = lo;
                    entry.hi = hi;
                    entry.last = ticks;
                    true
                }
                None => ticks.wrapping_sub(entry.last) <= TTL,
            }
        });
    }

    // 3) 服务端才有的全量名单：自己开的世界 / 自己装了 mod 的服务器。
    //    客户端上这个接口只会回自己（id 相同，被上面跳过）。
    if ticks % ONLINE_EVERY == 0
        && let Some(player) = host.local_player()
        && let Some(level) = player.level(host)
        && let Some(list) = level.online_players(host)
    {
        for them in list {
            let id = them.entity().id();
            if id == me {
                continue;
            }
            if let Some(pos) = them.entity().position(host) {
                upsert(id, them.entity(), host as &dyn ClientHost, pos, them.name(host), ticks);
            }
        }
    }

    // 4) 在线人数（Tab 列表）：只在 tick 里问一次，HUD 每帧读缓存。
    if ticks % ONLINE_EVERY == 0 {
        let listed = host
            .client_session()
            .client_tab_list()
            .map(|list| list.entries.len())
            .unwrap_or(0);
        ONLINE.store(listed, Ordering::Relaxed);
    }

}

/// 这个人的碰撞箱：优先问宿主（姿势、骑乘都有影响），读不到就按 0.6×1.8 兜底。
fn box_of(handle: EntityRef, host: &dyn ClientHost, pos: [f64; 3]) -> ([f64; 3], [f64; 3]) {
    if let Some([lo, hi]) = handle.bounding_box(host) {
        return (lo, hi);
    }
    let half = BODY * 0.5;
    (
        [pos[0] - half, pos[1], pos[2] - half],
        [pos[0] + half, pos[1] + HEIGHT, pos[2] + half],
    )
}

fn upsert(
    id: u32,
    handle: EntityRef,
    host: &dyn ClientHost,
    pos: [f64; 3],
    name: Option<String>,
    ticks: u32,
) {
    let (lo, hi) = box_of(handle, host, pos);
    let mut tracked = lock(&TRACKED);
    if let Some(entry) = tracked.iter_mut().find(|entry| entry.id == id) {
        entry.lo = lo;
        entry.hi = hi;
        entry.last = ticks;
        if entry.name.is_none() {
            entry.name = name;
        }
        return;
    }
    if tracked.len() >= MAX_TRACKED {
        // 满了：先丢最久没更新的那个。
        if let Some((index, _)) = tracked
            .iter()
            .enumerate()
            .min_by_key(|(_, entry)| entry.last)
        {
            tracked.swap_remove(index);
        }
    }
    tracked.push(Tracked {
        id,
        handle,
        lo,
        hi,
        name,
        last: ticks,
    });
}

fn short_name(name: &str) -> String {
    let trimmed: String = name.chars().take(14).collect();
    if trimmed.chars().count() < name.chars().count() {
        format!("{trimmed}…")
    } else {
        trimmed
    }
}

/// 画框：`submit_custom_geometry`，同样只读缓存，不碰宿主。
pub fn draw(_host: &dyn ClientHost, event: &mut SubmitCustomGeometryEvent<'_>) {
    let cfg = chest::cfg();
    if !cfg.players {
        return;
    }
    let ticks = chest::ticks();
    if ticks == 0 {
        return;
    }
    let camera = event.view.camera;
    let range = cfg.prange;
    let width = cfg.width;
    // 0.9.25：pvp 开着时，`hrange` 内的玩家已经由 hostile 画红框（战斗目标），
    // 这里只补更远处的人，免得同一具身体上叠两套不同颜色的框。
    let skip = if cfg.pvp { cfg.hrange } else { 0.0 };

    let mut boxes: Vec<(f64, [f64; 3], [f64; 3], u32)> = {
        let tracked = lock(&TRACKED);
        tracked
            .iter()
            .filter_map(|entry| {
                // 0.9.27：距离按碰撞箱中心算（框画的就是这个箱子，蹲着的人不会
                // 因为固定 1.8 高就算偏差）。
                let dx = (entry.lo[0] + entry.hi[0]) * 0.5 - camera[0];
                let dy = (entry.lo[1] + entry.hi[1]) * 0.5 - camera[1];
                let dz = (entry.lo[2] + entry.hi[2]) * 0.5 - camera[2];
                let distance = dx * dx + dy * dy + dz * dz;
                if distance <= skip * skip {
                    return None;
                }
                (distance <= range * range).then_some((
                    distance,
                    entry.lo,
                    entry.hi,
                    if ticks.wrapping_sub(entry.last) > STALE_TICKS {
                        COLOR_STALE
                    } else {
                        COLOR
                    },
                ))
            })
            .collect()
    };
    if boxes.is_empty() {
        return;
    }
    boxes.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    boxes.truncate(MAX_BOXES);

    let mut lines = Vec::with_capacity(boxes.len() * 12);
    for (_, lo, hi, color) in boxes {
        lines.extend_from_slice(&body_lines(lo, hi, color, width));
    }
    event.draw.lines(&lines).ok();
}

fn body_lines(lo: [f64; 3], hi: [f64; 3], color: u32, width: f32) -> [WorldLine; 12] {
    let (x0, y0, z0) = (lo[0] - INFLATE, lo[1] - INFLATE, lo[2] - INFLATE);
    let (x1, y1, z1) = (hi[0] + INFLATE, hi[1] + INFLATE, hi[2] + INFLATE);
    let corner = |i: u8| -> [f64; 3] {
        [
            if i & 1 == 0 { x0 } else { x1 },
            if i & 2 == 0 { y0 } else { y1 },
            if i & 4 == 0 { z0 } else { z1 },
        ]
    };
    let mut out = [WorldLine::new(
        [0.0; 3],
        [0.0; 3],
        color,
        width,
        WorldDepth::ThroughWalls,
    ); 12];
    let mut n = 0;
    for a in 0u8..8 {
        for bit in [1u8, 2, 4] {
            let b = a | bit;
            if b != a {
                out[n] = WorldLine::new(
                    corner(a),
                    corner(b),
                    color,
                    width,
                    WorldDepth::ThroughWalls,
                );
                n += 1;
            }
        }
    }
    out
}

/// 左上角列表：几个人、叫什么、多远、在哪个方向。
pub fn hud(host: &dyn ClientHost, event: &mut GuiRenderPostEvent<'_>) {
    *lock(&HUD_BOTTOM) = 4.0;
    let cfg = chest::cfg();
    if !cfg.players || event.gui_hidden {
        return;
    }
    let ticks = chest::ticks();
    if ticks == 0 {
        return;
    }
    let Some(camera) = host.camera() else {
        return;
    };
    let range = cfg.prange;
    let range2 = range * range;

    let mut rows: Vec<(f64, String, String, bool)> = {
        let tracked = lock(&TRACKED);
        tracked
            .iter()
            .filter_map(|entry| {
                let dx = (entry.lo[0] + entry.hi[0]) * 0.5 - camera.position[0];
                let dy = (entry.lo[1] + entry.hi[1]) * 0.5 - camera.position[1];
                let dz = (entry.lo[2] + entry.hi[2]) * 0.5 - camera.position[2];
                let distance = dx * dx + dy * dy + dz * dz;
                if distance > range2 {
                    return None;
                }
                let distance = distance.sqrt();
                let stale = ticks.wrapping_sub(entry.last) > STALE_TICKS;
                let name = match &entry.name {
                    Some(name) => short_name(name),
                    None => format!("#{}", entry.id),
                };
                let mut label = format!("{name}  {:.0}m", distance);
                if stale {
                    label.push_str("  (旧)");
                } else {
                    label.push_str("  ");
                    label.push_str(arrow(camera.yaw, dx, dz));
                }
                Some((distance, label, name, stale))
            })
            .collect()
    };
    let listed = ONLINE.load(Ordering::Relaxed);
    if rows.is_empty() && listed <= 1 {
        return;
    }
    rows.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    rows.truncate(HUD_MAX);

    let batch = &mut event.batch;
    let size = batch.size();
    let x = 4.0f32;
    // 0.9.13：往下让 36 px。左上角最上面两行（y=4 / y=26）留给连锁挖矿 mod 的
    // 操作提示，两个 mod 同装时原来这两块是叠着的。
    let mut y = 40.0f32;
    let header = if listed > 1 {
        format!("附近玩家 {}/在线 {}", rows.len(), listed)
    } else {
        format!("附近玩家 {}", rows.len())
    };
    if size[0] < 60.0 || size[1] < 40.0 {
        return;
    }
    batch.text(&header, [x, y], COLOR_HUD, true);
    y += 10.0;
    for (distance, label, _name, stale) in &rows {
        let color = if *stale {
            COLOR_STALE
        } else if *distance <= 16.0 {
            COLOR_NEAR
        } else {
            COLOR_FAR
        };
        batch.text(label, [x, y], color, true);
        y += 10.0;
    }
    *lock(&HUD_BOTTOM) = y;
}

fn arrow(yaw: f32, dx: f64, dz: f64) -> &'static str {
    const ARROWS: [&str; 8] = ["↑", "↗", "→", "↘", "↓", "↙", "←", "↖"];
    let yaw = (yaw as f64).to_radians();
    // 原版 yaw：0 朝 +Z（南），90 朝 -X（西）。
    let fx = -yaw.sin();
    let fz = yaw.cos();
    let rx = -fz;
    let rz = fx;
    let forward = dx * fx + dz * fz;
    let right = dx * rx + dz * rz;
    let mut angle = right.atan2(forward).to_degrees();
    if angle < 0.0 {
        angle += 360.0;
    }
    let index = (((angle + 22.5) / 45.0) as usize) % 8;
    ARROWS[index]
}
