//! 创造式飞行（从 `flight.hmod` 2.0.0 并进来的那块功能）。
//!
//! 两条路一起走，和原版创造飞行一样：
//!
//! 1. **本地有世界服务端**（单人存档、局域网房主）：服务端每条 `player_tick_pre`
//!    把玩家的能力改成「允许飞行 + 正在飞行」，速度用创造值 —— 这就是原版创造的
//!    手感（双击空格起降、按空格上升、潜行下降都由引擎自己算）。
//! 2. **连别人的服务器**（本地没有世界服务端）：只能做客户端预测，每 tick 用
//!    `push_player` 抵消重力。但服务器是权威的，它自己算出来的位置和预测的差太多
//!    就会把人拉回去 —— **这条路必然被拉回**，所以默认关着（设置项 `remote`），
//!    打开时也用更小的速度，尽量让拉扯轻一点。
//!
//! 开关是设置项 `flight`（默认关）。关掉时服务端那条路会把之前给出去的能力收回来，
//! 不然角色会一直飘着。设置项 `flyfight`（默认关）：飞着并且在移动时，把视角
//! 自动吸到最近的生物上并在触及范围内落刀 —— 判断逻辑在这儿，动手在 `hostile`。

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use mod_api::{ClientHost, PlayerTickPreEvent, Registrar, ServerHost, SettingSpec, Text};

/// 原版每 tick 的重力（速度增量）。
const GRAVITY: f32 = 0.08;
/// 远程预测用的减速版：抵消重力 + 按键位移，但幅度比原版创造小一圈。
const R_ASCEND: f32 = 0.14;
const R_DESCEND: f32 = 0.14;
const R_CRUISE: f32 = 0.16;
/// 服务端那一侧的默认飞行速度（原版创造是 0.05，这里默认 0.1 = 原版 2 倍）。
const FLY_SPEED: f32 = 0.1;
/// 0.12.0：飞行速度设置（写进玩家能力里的 `fly_speed`）上下限、步长与默认值。
/// 原版创造是 0.05；越大飞得越快。
/// 0.14.9：上限从 1.0 拉到 5.0（原版 100 倍），滑块还是 0.05 一档。
/// 0.15.0：上限再抬到 200.0（原版 4000 倍，约 2000 格/秒），参数面板里的这根滑块
/// 改成**对数刻度**（`menu::Kind::LogRange`）—— 低段每像素只挪一点点，拖到最右
/// 才是 200，0.05～200 这么宽的跨度也能一只手拖到位，玩家想多快就多快。
/// 真正的天花板不在这个数上：每刻位移一大，先撞上的是区块加载跟不上（撞进没生成的
/// 地方会卡住/掉虚空）和碰撞箱扫描的卡顿，所以没再往上放。
pub(crate) const FLYSPEED_MIN: f64 = 0.05;
pub(crate) const FLYSPEED_MAX: f64 = 200.0;
/// 注册用的步长。面板里那根是对数刻度、自己按两位小数取整，所以这里给 0.01
/// （步长太粗的话，写进去的 3.16 会被按 0.05 回读成 3.15，滑块会来回抖）。
pub(crate) const FLYSPEED_STEP: f64 = 0.01;
const FLYSPEED_DEFAULT: f64 = 0.1;
/// 超过这个速度就提醒一次：再快不是飞不动，是区块还没生成（0.15.0）。
const FAST_WARN: f64 = 10.0;

/// 这份能力是我们给出去的（关掉时要记得收回，别碰别的 mod 给的能力）。
static GRANTED: AtomicBool = AtomicBool::new(false);

/// 开关的当前值。服务端那一半读不到设置项（`ServerHost` 没有 `setting_bool`），
/// 所以由客户端那一半每 tick 写进来，服务端读这个。
static WANT: AtomicBool = AtomicBool::new(false);

/// 远程服务器"没法飞"的提示每个世界只说一次。
static NOTED: AtomicBool = AtomicBool::new(false);

/// 0.15.0：飞行速度超过 `FAST_WARN` 的提醒，每个世界也说一次。
static NOTED_FAST: AtomicBool = AtomicBool::new(false);

/// 0.12.0：当前飞行速度（f32 的位模式）。客户端每 tick 把设置项 `flyspeed` 写进来，
/// 服务端那一半（拿不到设置项）读它设到玩家能力上。
static SPEED_BITS: AtomicU32 = AtomicU32::new(0);
/// 进世界时是否已经把这个开关的默认值提示过（保底处理）。
const _: () = ();

pub fn register(r: &mut dyn Registrar) {
    let _ = r.register_setting(
        SettingSpec::toggle("flight", "创造式飞行", false)
            .tooltip("单人/自己是房主：直接给创造飞行能力（原版手感，双击空格起降）。连别人服务器：需要在下面打开「远程服务器预测飞行」，否则飞不起来。关掉时会把给出去的能力收回来。"),
    );
    let _ = r.register_setting(
        SettingSpec::toggle("remote", "远程服务器预测飞行（会被拉回）", false)
            .tooltip("只在客户端算，服务端不认这个位置，所以每过一会儿就会被拉回原处，飞得越快越明显。只在必须玩别人服务器时打开。"),
    );
    let _ = r.register_setting(
        SettingSpec::range(
            "flyspeed",
            "飞行速度（原版 0.05）",
            FLYSPEED_MIN,
            FLYSPEED_MAX,
            FLYSPEED_STEP,
            FLYSPEED_DEFAULT,
        )
        .tooltip("飞行速度直接写进玩家能力：原版创造 0.05，默认 0.10（2 倍）。0.20～0.30 已经很快；0.15.0 起上限到 200（原版 4000 倍），而且这根滑块在参数面板里是**对数刻度** —— 左边几像素就是 0.05 往 0.2 走，越往右一格跨得越大，拖到最右才是 200。上不封顶的地方不在这个数：飞太快先撞上的是区块加载（撞进没生成的地方会卡住、掉虚空）。只对单人/自己的服务器生效，远程预测按同比例加速。"),
    );
    let _ = r.register_setting(
        SettingSpec::toggle("flyfight", "飞行时自动索敌/落刀", false)
            .tooltip("开着飞行并且在移动时：视角自动转向最近的生物，进入触及距离就按原版节奏左键。只打生物，不打玩家。"),
    );
}

/// 服务端那一半：自己开的世界里把飞行能力发给玩家（关掉时收回）。
pub fn tick_server(h: &mut dyn ServerHost, event: &mut PlayerTickPreEvent) {
    let on = WANT.load(Ordering::Relaxed) || crate::server_options::enabled(crate::server_options::FLIGHT);
    let player = event.player;
    if !on {
        if GRANTED.swap(false, Ordering::Relaxed) {
            if let Some(mut abilities) = player.abilities(h) {
                if abilities.may_fly {
                    abilities.may_fly = false;
                    abilities.flying = false;
                    let _ = player.set_abilities(h, abilities);
                }
            }
        }
        return;
    }
    let Some(mut abilities) = player.abilities(h) else {
        return;
    };
    GRANTED.store(true, Ordering::Relaxed);
    let bits = SPEED_BITS.load(Ordering::Relaxed);
    let speed = if bits == 0 {
        FLY_SPEED
    } else {
        f32::from_bits(bits).clamp(FLYSPEED_MIN as f32, FLYSPEED_MAX as f32)
    };
    if abilities.may_fly && abilities.flying {
        // 0.12.0：飞着的时候在设置里调了速度，下一 tick 立刻跟上。
        if (abilities.fly_speed - speed).abs() > 1e-4 {
            abilities.fly_speed = speed;
            let _ = player.set_abilities(h, abilities);
        }
        return;
    }
    abilities.may_fly = true;
    abilities.flying = true;
    abilities.fly_speed = speed;
    let _ = player.set_abilities(h, abilities);
}

/// 客户端那一半：同步开关值；连别人的服务器时做可选的位置预测。
pub fn tick_client(h: &mut dyn ClientHost, event: &mut PlayerTickPreEvent) {
    let on = h.setting_bool("flight").unwrap_or(false);
    WANT.store(on, Ordering::Relaxed);
    let speed = h
        .setting_f64("flyspeed")
        .unwrap_or(FLYSPEED_DEFAULT)
        .clamp(FLYSPEED_MIN, FLYSPEED_MAX) as f32;
    SPEED_BITS.store(speed.to_bits(), Ordering::Relaxed);
    // 0.15.0：拉太高时提一句真正的瓶颈，每个世界只说一次。
    if on && speed as f64 > FAST_WARN && !NOTED_FAST.swap(true, Ordering::Relaxed) && h.playing() {
        let _ = h.chat_line(Text::literal(
            "[Easy_PVE] 飞行速度已经超过 10（原版 200 倍）。再往上飞不动不是速度不够，\
             而是区块生成跟不上：一口气冲进没加载的地方会卡住、甚至掉出世界。\
             真要赶路，速度 5～15 之间配合关掉远处渲染最省事，或者直接用 /tp。",
        ));
    }
    if !on {
        return;
    }
    let player = event.player;
    // 本地已经在飞（单人/房主那条路已经生效）就不再推。
    if player.may_fly(h).unwrap_or(false) {
        return;
    }
    // 走到这儿说明服务端没给飞行能力 —— 连的是别人的服务器。
    // 纯客户端的位移一定会被服务端纠正，默认不推，只提示一次。
    let remote = h.setting_bool("remote").unwrap_or(false);
    if !remote {
        if !NOTED.swap(true, Ordering::Relaxed) && h.playing() {
            let _ = h.chat_line(Text::literal(
                "[Easy_PVE] 这个服务器没给飞行能力，创造式飞行在这里用不了（客户端预测会被服务端拉回）。\
                 单人存档 / 自己开房间就正常。确实要在服务器上滑翔，可在参数面板打开「远程服务器预测飞行」，代价是会被拉回。",
            ));
        }
        return;
    }
    let down = |key: &str| {
        h.mapping(key)
            .ok()
            .flatten()
            .map(|m| m.down)
            .unwrap_or(false)
    };
    let jump = down("key.jump");
    let sneak = down("key.sneak");

    // 0.12.0：远程预测的推力按当前飞行速度相对默认 0.1 的倍数缩放。
    // 0.14.9：上限跟着速度上限一起放大（原来夹 10，5.0 的速度只能拿到 10 倍推力）。
    // 0.15.0：上限 200 对应 200 倍推力；远程那条路本来就会被拉回，这里只是别让
    // 高档位的推力被夹住后"越调越没反应"。
    let gain = (speed / FLY_SPEED).clamp(0.5, 200.0);
    let mut kick = [0.0f32, GRAVITY, 0.0f32];
    if jump {
        kick[1] += R_ASCEND * gain;
    }
    if sneak {
        kick[1] -= R_DESCEND * gain;
    }

    // 水平方向跟视角走（创造飞行那样）。
    // 0.12.2：修正方向 —— 原版 yaw=0 朝 +Z，水平前向 = (-sin yaw, cos yaw)，
    // 右向 = (-cos yaw, -sin yaw)。旧代码把"前向的 Z"和"右向的 X"符号写反了，
    // 按前进/后退会往反方向走、左右也会反。
    if let Some([yaw, pitch]) = player.entity().rotation(h) {
        let yaw = yaw.to_radians();
        let pitch = pitch.to_radians();
        let cp = pitch.cos();
        let mut ahead = 0.0f32;
        if down("key.forward") {
            ahead += 1.0;
        }
        if down("key.back") {
            ahead -= 1.0;
        }
        let mut strafe = 0.0f32;
        if down("key.right") {
            strafe += 1.0;
        }
        if down("key.left") {
            strafe -= 1.0;
        }
        let sx = yaw.sin();
        let cz = yaw.cos();
        // 前向：(-sin, cos)（乘俯仰 cos）；右向：(-cos, -sin)。
        let vx = -sx * cp * ahead - cz * strafe;
        let vz = cz * cp * ahead - sx * strafe;
        kick[0] = vx * R_CRUISE * gain;
        kick[2] = vz * R_CRUISE * gain;
    }

    h.push_player(kick);
}

/// 现在是不是"在飞"：本地世界给了能力，或者远程预测开着（那条路自己就是飞行）。
pub fn flying(host: &dyn ClientHost) -> bool {
    if !host.setting_bool("flight").unwrap_or(false) {
        return false;
    }
    let Some(player) = host.local_player() else {
        return false;
    };
    if player.may_fly(host).unwrap_or(false) {
        return true;
    }
    host.setting_bool("remote").unwrap_or(false)
}

/// 飞行战斗要不要接管：开着飞行、人正在移动（前后左右/上下任意一个键按着）。
///
/// 只在移动时接管 —— 悬停不动的时候不去抢玩家的视角和准星。
pub fn combat(host: &dyn ClientHost) -> bool {
    if !host.setting_bool("flyfight").unwrap_or(false) {
        return false;
    }
    if !flying(host) {
        return false;
    }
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

/// 进世界时把"提示过"的标记清掉（下一个世界再提示一次）。
pub fn reset_notes() {
    NOTED.store(false, Ordering::Relaxed);
    NOTED_FAST.store(false, Ordering::Relaxed);
}
