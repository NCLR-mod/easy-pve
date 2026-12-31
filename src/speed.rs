//! 实测速度表（0.16.0，0.16.1 加了停滞与单刻实走）。
//!
//! 为什么要有它：`flyspeed` 写进的是玩家能力里的 `fly_speed`，那是"要求值"，
//! 不是"跑出来的值"。速度拉高以后，真正限制你的是服务端（移动过快拉回）、
//! 区块加载（冲进没生成的地方会卡住）和渲染精度，这些都不会体现在设置里 ——
//! 只能量。这个模块每客户端 tick 读一次自己的坐标，跟上一 tick 比出位移：
//!
//! * 近 20 tick（1 秒）的位移和 = **格/秒**；平均值 = **格/刻**（每 tick 多少格）。
//! * 峰值：进这个世界以来最大的那一个 1 秒窗口。
//! * 被拽回：某一 tick 的位移**又大又反向**（超过 64 格且和上一 tick 方向夹角
//!   大于 120°），那就是服务端把你拉回原处，计数 +1。
//! * 停滞（0.16.1）：按着移动键、这一 tick 位移却不到半格 —— 一秒里有多少刻
//!   是"想走而没走动"。这个数一高，跑不快的责任就在世界/服务端，不在设置。
//! * 实走（0.16.1）：这一秒里最大的**单刻**位移，拿来跟"应"对比：应 2222、
//!   实走 11，说明每 tick 只被放行 11 格。
//!
//! 换算参考（原版创造的稳态关系：每 tick 速度 = fly_speed / 0.09）：
//! 每刻格数 ≈ 11.1 × fly_speed，每秒格数 ≈ 222 × fly_speed。
//! 面板里同时显示"设置值应该跑多少"，实测明显小于理论就是被卡住/被拉回了。
//!
//! 只读客户端位置，不写任何世界数据；换世界/换维度自动清空，不会把传送门那一下
//! 的几千格算成速度。

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use mod_api::{ClientHost, GuiRenderPostEvent, Registrar, SettingSpec};

use crate::chest;

/// 一个统计窗口多少 tick（20 tick = 1 秒）。
const WINDOW: usize = 20;
/// 位移超过这个格数、且方向反向，才算"被拽回"。
const PULL_MIN: f32 = 64.0;
/// 理论换算：每 tick 格数 = 这个系数 × fly_speed（0.09 是飞行摩擦的稳态解）。
const PER_TICK_PER_SPEED: f32 = 11.11;
/// HUD 行距，和其他模块保持一致。
const LINE_H: f32 = 10.0;
const COLOR_HEAD: u32 = 0xFF_9A_E6FF;
const COLOR_OK: u32 = 0xFF_E8_E8E8;
const COLOR_BAD: u32 = 0xFF_FF_8A_6A;

static ENABLED: AtomicBool = AtomicBool::new(false);
/// 峰值（格/秒，f32 位模式）。
static PEAK_BITS: AtomicU32 = AtomicU32::new(0);
/// 被服务端拽回的次数。
static PULLS: AtomicU32 = AtomicU32::new(0);

/// 上一 tick 的位置。
static LAST: Mutex<Option<[f64; 3]>> = Mutex::new(None);
/// 上一 tick 的位移向量（判断"反向"用）。
static PREV_MOVE: Mutex<Option<[f32; 3]>> = Mutex::new(None);
/// 上一 tick 的维度名；变了就当作传送，跳过这一次位移。
static LAST_DIM: Mutex<Option<String>> = Mutex::new(None);
/// 最近 `WINDOW` 个 tick 的位移（格，附带"这一 tick 有没有按移动键"）。
static WIN: Mutex<VecDeque<(f32, bool)>> = Mutex::new(VecDeque::new());
/// 当前设置的速度值（HUD 里跟实测对照）。
static SET_SPEED_BITS: AtomicU32 = AtomicU32::new(0);

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 这一 tick 玩家按着方向键没有（前后左右/上下任意一个）。
///
/// 0.16.1：只有"按着键却几乎没挪"才算**停滞** —— 悬停不动时位移当然是 0，
/// 不区分的话停滞数永远是满的，读数就没意义了。
fn moving(host: &dyn ClientHost) -> bool {
    [
        "key.forward",
        "key.back",
        "key.left",
        "key.right",
        "key.jump",
        "key.sneak",
    ]
    .iter()
    .any(|key| {
        host.mapping(key)
            .ok()
            .flatten()
            .map(|m| m.down)
            .unwrap_or(false)
    })
}

fn peak() -> f32 {
    f32::from_bits(PEAK_BITS.load(Ordering::Relaxed))
}

pub fn register(r: &mut dyn Registrar) {
    let _ = r.register_setting(
        SettingSpec::toggle("speedo", "实测速度表", false)
            .tooltip("屏幕左侧（坐标列表下面）显示真实位移速度：近 1 秒的「格/秒」、平均「格/刻」、进世界以来的峰值。第二行是「设置值 → 理论上应该每刻多少格」和「这一秒最大的单刻实走」；第三行是「停滞」——按着方向键却几乎没走动的那几刻，以及被服务端拽回的次数。停滞一高、实走远小于应，就说明卡你的是区块加载或服务端，而不是速度设置。"),
    );
}

/// 换世界/换维度：清空窗口，别把传送那一下算成速度。
pub fn reset() {
    *lock(&LAST) = None;
    *lock(&PREV_MOVE) = None;
    lock(&WIN).clear();
    PEAK_BITS.store(0.0f32.to_bits(), Ordering::Relaxed);
    PULLS.store(0, Ordering::Relaxed);
}

/// 每个客户端 tick：读位置 → 算位移 → 维护窗口/峰值/拉回次数。
pub fn tick(host: &mut dyn ClientHost) {
    let on = host.setting_bool("speedo").unwrap_or(false);
    ENABLED.store(on, Ordering::Relaxed);
    if chest::ticks() == 1 {
        reset();
        *lock(&LAST_DIM) = None;
    }
    let setting = host
        .setting_f64("flyspeed")
        .unwrap_or(0.1)
        .clamp(0.05, 200.0) as f32;
    SET_SPEED_BITS.store(setting.to_bits(), Ordering::Relaxed);
    if !on {
        *lock(&LAST) = None;
        return;
    }

    let dim = host.dimension().to_string();
    {
        let mut last_dim = lock(&LAST_DIM);
        if last_dim.as_deref() != Some(dim.as_str()) {
            // 进世界 / 过传送门 / 换维度：位置会瞬移，这一下不算位移。
            *last_dim = Some(dim);
            *lock(&LAST) = None;
            *lock(&PREV_MOVE) = None;
            lock(&WIN).clear();
        }
    }

    let Some(player) = host.local_player() else {
        *lock(&LAST) = None;
        return;
    };
    let Some(pos) = player.entity().position(host) else {
        *lock(&LAST) = None;
        return;
    };
    let prev = lock(&LAST).replace(pos);
    let Some(prev) = prev else {
        return;
    };
    let d = [
        (pos[0] - prev[0]) as f32,
        (pos[1] - prev[1]) as f32,
        (pos[2] - prev[2]) as f32,
    ];
    let dist = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
    if !dist.is_finite() {
        return;
    }

    // 被拽回：位移又大又反向（服务端把你送回原处时就是这一下）。
    if let Some(prev_move) = *lock(&PREV_MOVE) {
        let pm = (prev_move[0] * prev_move[0]
            + prev_move[1] * prev_move[1]
            + prev_move[2] * prev_move[2])
            .sqrt();
        if dist > PULL_MIN && pm > 1e-3 {
            let dot = d[0] * prev_move[0] + d[1] * prev_move[1] + d[2] * prev_move[2];
            let cos = dot / (dist * pm);
            if cos < -0.5 {
                PULLS.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    *lock(&PREV_MOVE) = Some(d);

    let pressed = moving(host);
    let mut win = lock(&WIN);
    if win.len() >= WINDOW {
        win.pop_front();
    }
    win.push_back((dist, pressed));
    // 窗口没满时按已有时长的速率折算，刚进世界也能给出一个像样的数。
    let sum: f32 = win.iter().map(|(d, _)| *d).sum();
    let per_sec = if win.len() >= WINDOW {
        sum
    } else {
        sum * (WINDOW as f32 / win.len() as f32)
    };
    if per_sec > peak() {
        PEAK_BITS.store(per_sec.to_bits(), Ordering::Relaxed);
    }
}

/// HUD：接在其他模块的左上角信息后面，两行。
pub fn hud(_host: &dyn ClientHost, event: &mut GuiRenderPostEvent<'_>) {
    if event.gui_hidden || chest::ticks() == 0 || !ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let win = lock(&WIN);
    if win.is_empty() {
        return;
    }
    let sum: f32 = win.iter().map(|(d, _)| *d).sum();
    let per_sec = if win.len() >= WINDOW {
        sum
    } else {
        sum * (WINDOW as f32 / win.len() as f32)
    };
    let per_tick = sum / win.len() as f32;
    // 0.16.1：卡住的 tick 数（按着键、位移却不到半格）与窗口里最大的一步。
    // 这两个数决定了"跑不快"到底是服务器不让走，还是世界没跟上。
    let stalls = win.iter().filter(|(d, m)| *m && *d < 0.5).count();
    let biggest = win.iter().fold(0.0f32, |a, (d, _)| a.max(*d));
    drop(win);

    let setting = f32::from_bits(SET_SPEED_BITS.load(Ordering::Relaxed));
    let want_tick = setting * PER_TICK_PER_SPEED;
    let pulls = PULLS.load(Ordering::Relaxed);
    // 实测不到理论的四成，就上橙色 —— 那种情况基本就是被区块加载或服务端拖住了。
    let color = if pulls > 0 || (want_tick > 1.0 && per_tick < want_tick * 0.4) {
        COLOR_BAD
    } else {
        COLOR_OK
    };

    let x = 4.0f32;
    let mut y = crate::players::hud_bottom().max(4.0) + 2.0;
    event.batch.text(
        &format!(
            "速度 {} 格/秒 · {:.2} 格/刻 · 峰 {}",
            number(per_sec),
            per_tick,
            number(peak())
        ),
        [x, y],
        color,
        true,
    );
    y += LINE_H;
    event.batch.text(
        &format!("设置 {setting:.2} → 应 {want_tick:.1} 格/刻 · 实走 {biggest:.1}"),
        [x, y],
        COLOR_HEAD,
        true,
    );
    y += LINE_H;
    let mut third = format!("停滞 {stalls}/{WINDOW} 刻");
    if pulls > 0 {
        third.push_str(&format!(" · 被拽回 {pulls} 次"));
    }
    event.batch.text(&third, [x, y], COLOR_HEAD, true);
    y += LINE_H;
    crate::players::set_hud_bottom(y);
}

/// 大数字不带小数点（几千格/秒时小数点全是噪声），小的保留一位。
fn number(v: f32) -> String {
    if v >= 100.0 {
        format!("{v:.0}")
    } else {
        format!("{v:.1}")
    }
}
