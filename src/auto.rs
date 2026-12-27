//! 自动前进（0.17.0）与挂机档（0.17.1）：一个屏幕上的按钮，加一道"潜行"闸门。
//!
//! 三个部件：
//!
//! * **按钮**（`menu::button` 画，原版 `widget_button`）：点一下开、再点一下关，
//!   不用为了一次长距离赶路去设置界面里翻。
//! * **潜行闸门**：开着的时候，只有**按住潜行键**才真的往前推；手指一松立刻停。
//!   这既是"防误触"，也是"防止自动起飞" —— 潜行在创造飞行里就是往下的键，
//!   按着它飞，人只会贴着自己设的高度走，不可能一边没人管一边自己爬到天上。
//! * **挂机档**（`autoafk`）：不用手指按住，模组自己把这个闸门压住，并且接管
//!   竖直方向 —— 把高度钉在开启那一刻，既不往下沉也不往上飘，所以可以真的
//!   一直放着不管。撞上东西走不动时，目标高度自动抬 2 格，最多抬 64 格。
//!
//! 推力怎么算：原版飞行稳态是 `每刻位移 = 推力 / 0.09`（空中横向摩擦 0.91），
//! 反过来 `推力 = 0.09 × 目标每刻位移`，而目标每刻位移 = `11.11 × 设置值`
//! （和实测速度表同一套换算），两者一乘就是 `推力 = 设置值`。也就是说把
//! 「飞行速度」设成 5，这里每 tick 就推 5 格/刻，稳态正好是设置值该有的速度。
//! 唯一的上限来自 `push_player`：每轴最多 4，超过就按 4 算（稳态约 44 格/刻、
//! 888 格/秒），再往上写得看服务端和区块给不给。
//!
//! 方向只取**水平**：yaw 决定往哪走，pitch 完全不参与。抬头低头都不会改变
//! 前进方向，也就不会"看着天就往上飘"。

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use mod_api::{ClientHost, PlayerTickPreEvent, Registrar, SettingSpec, Text};

use crate::menu::MOD_ID;

/// `push_player` 每轴的上限（游戏侧 `native_motion.rs` 的 `PUSH_MAX`），超过按它算。
const PUSH_MAX: f32 = 4.0;
/// 空中横向摩擦 0.91 的稳态系数：`每刻位移 = 推力 / 0.09`。
const DRAG: f32 = 0.09;
/// 与实测速度表同一套换算：每刻格数 = 11.11 × 设置值。
const PER_TICK_PER_SPEED: f32 = 11.11;
/// 挂机档的高度环：每格偏差给多少格/刻的期望速度。
const HOLD_KP: f64 = 0.25;
/// 高度环的期望速度上限（格/刻）。
const HOLD_MAX_V: f64 = 3.0;
/// 这一 tick 的水平位移小于它，就当作撞上东西走不动了。
const BLOCKED_STEP: f64 = 0.5;
/// 走不动时每次把目标高度抬这么多格。
const HOP_STEP: f64 = 2.0;
/// 越障最多累计抬这么多格（别一路爬到建筑高度上限）。
const HOP_MAX: f64 = 64.0;

/// 开关状态（每 tick 从设置项同步，按钮点一下就是改它）。
static ON: AtomicBool = AtomicBool::new(false);
/// "按住潜行才走"这句提示，每个世界只说一次。
static NOTED: AtomicBool = AtomicBool::new(false);
/// 挂机档钉住的高度（`None` = 下一 tick 按当前高度重新钉）。
static TARGET_Y: Mutex<Option<f64>> = Mutex::new(None);
/// 上一 tick 的位置，用来发现"撞上了"。
static LAST_POS: Mutex<Option<[f64; 3]>> = Mutex::new(None);

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub fn register(r: &mut dyn Registrar) {
    let _ = r.register_setting(
        SettingSpec::toggle("auto", "自动前进（按住潜行才走）", false)
            .tooltip("屏幕上的「自动前进」按钮就是它。开着的时候，模组替你一直按着前进：方向只看水平（抬头低头不影响），速度跟着「飞行速度」设置走。保险是潜行键 —— 必须按住潜行才真的往前推，松手立刻停，所以不会在你没看着的时候自己起飞或者一路爬升。想整段路都不用手按，打开下面的「挂机」。"),
    );
    let _ = r.register_setting(
        SettingSpec::toggle("autoafk", "挂机（替你按住潜行、锁高度）", false)
            .tooltip("要配合上面的「自动前进」一起用。开着时不用按住潜行键，模组自己压住这道闸：高度钉在打开那一刻 —— 不往下沉也不往上飘，撞上东西走不动会自动抬 2 格（最多 64 格）再往前。路上只要「飞行速度」够、区块跟得上，就可以真的放着不管。注意设备别锁屏、别切后台，服务器那边也别把世界边界设得太近。"),
    );
}

/// 进世界时清状态：提示重说一遍，高度环重新钉。
pub fn reset() {
    NOTED.store(false, Ordering::Relaxed);
    *lock(&TARGET_Y) = None;
    *lock(&LAST_POS) = None;
}

/// 现在开着没有（按钮和 HUD 都用它显示状态）。
pub fn on(host: &dyn ClientHost) -> bool {
    host.setting_bool("auto").unwrap_or(false)
}

/// 挂机档开着没有。
pub fn afk(host: &dyn ClientHost) -> bool {
    on(host) && host.setting_bool("autoafk").unwrap_or(false)
}

/// 按钮点一下：开/关，并说一声。
pub fn toggle(host: &mut dyn ClientHost) {
    let next = !on(host);
    host.set_setting(MOD_ID, "auto", if next { "true" } else { "false" });
    ON.store(next, Ordering::Relaxed);
    *lock(&TARGET_Y) = None;
    *lock(&LAST_POS) = None;
    if host.playing() {
        let line = if next {
            "[Easy_PVE] 自动前进已开：按住潜行键才会往前推（松手立刻停），速度跟着「飞行速度」设置走。想全程不按，去参数面板打开「挂机」。再点一下按钮就是关。"
        } else {
            "[Easy_PVE] 自动前进已关。"
        };
        let _ = host.chat_line(Text::literal(line));
    }
}

/// 客户端每 tick：开着 → 闸门放行 → 沿水平前向推一把（挂机档另外钉住高度）。
pub fn tick_client(h: &mut dyn ClientHost, _event: &mut PlayerTickPreEvent) {
    let on = on(h);
    ON.store(on, Ordering::Relaxed);
    if !on || !h.playing() {
        return;
    }
    let down = |key: &str| {
        h.mapping(key)
            .ok()
            .flatten()
            .map(|m| m.down)
            .unwrap_or(false)
    };
    let afk = h.setting_bool("autoafk").unwrap_or(false);
    let jump = down("key.jump");
    let sneak = down("key.sneak");
    // 闸门：手按的潜行，或者挂机档替我们按住的那一个。
    if !sneak && !afk {
        *lock(&TARGET_Y) = None;
        *lock(&LAST_POS) = None;
        if !NOTED.swap(true, Ordering::Relaxed) {
            let _ = h.chat_line(Text::literal(
                "[Easy_PVE] 自动前进开着：按住潜行键（蹲键）它才会走，松手就停。不想按就去面板开「挂机」。",
            ));
        }
        return;
    }
    // 得先真的在飞（单人创造飞行，或者远程预测开着），不然地面上按着蹲键乱滑没意义。
    if !crate::flight::flying(h) {
        return;
    }
    let Some(player) = h.local_player() else {
        return;
    };
    let Some([yaw, _pitch]) = player.entity().rotation(h) else {
        return;
    };
    let speed = h
        .setting_f64("flyspeed")
        .unwrap_or(0.1)
        .clamp(crate::flight::FLYSPEED_MIN, crate::flight::FLYSPEED_MAX) as f32;
    // 推力 = 0.09 × 目标每刻位移，而目标每刻位移 = 11.11 × 设置值 → 推力 = 设置值。
    let push = (speed * PER_TICK_PER_SPEED * DRAG).clamp(0.0, PUSH_MAX);
    let yaw = yaw.to_radians();
    // 原版 yaw=0 朝 +Z：水平前向 = (-sin, cos)。
    let vx = -yaw.sin() * push;
    let vz = yaw.cos() * push;

    // 手按的潜行（挂机档没开）：竖直方向一格都不碰，交给原版。
    if !afk {
        *lock(&TARGET_Y) = None;
        *lock(&LAST_POS) = None;
        h.push_player([vx, 0.0, vz]);
        return;
    }

    // ---- 挂机档：钉住高度，走不动就抬 ----
    let Some(pos) = player.entity().position(h) else {
        h.push_player([vx, 0.0, vz]);
        return;
    };
    let blocked = match *lock(&LAST_POS) {
        Some(p) => {
            let (dx, dz) = (pos[0] - p[0], pos[2] - p[2]);
            (dx * dx + dz * dz).sqrt() < BLOCKED_STEP
        }
        None => false,
    };
    *lock(&LAST_POS) = Some(pos);

    let mut target = {
        let slot = lock(&TARGET_Y);
        slot.unwrap_or(pos[1])
    };
    if blocked {
        target = (target + HOP_STEP).min(pos[1] + HOP_MAX);
    }
    // 玩家自己按了上/下：让位，并把目标挪到当前高度，别跟他抢。
    if jump || sneak {
        target = pos[1];
    }
    *lock(&TARGET_Y) = Some(target);
    if jump || sneak {
        h.push_player([vx, 0.0, vz]);
        return;
    }

    // 高度环：期望速度 = 偏差 × Kp，推力 = 期望速度 - 当前速度（抵消重力/惯性）。
    let vy = player.entity().velocity(h).map_or(0.0, |v| v[1]);
    let desired = ((target - pos[1]) * HOLD_KP).clamp(-HOLD_MAX_V, HOLD_MAX_V);
    let push_y = (desired - vy).clamp(-(PUSH_MAX as f64), PUSH_MAX as f64) as f32;
    h.push_player([vx, push_y, vz]);
}
