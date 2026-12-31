//! 敌对生物：红色发光高亮 + 穿墙框 + 靠近自动攻击 + 远程辅助瞄准 + 游戏内开关。
//!
//! 五条路各自独立：
//!
//! 1. **高亮**用 `entity_outline`（客户端每帧为每个被绘制的实体问一次颜色），
//!    只改这一帧画出来的颜色，服务端和别的玩家看不见。
//! 2. **穿墙框**：位置全靠每 tick 一次的 `handle.position`，两个样本（上一 tick /
//!    这一 tick）之间按渲染的 `partial_tick` 线性插值 —— 原版画这只怪用的就是同一
//!    对数据，所以框和怪贴在同一处，不会像 0.9.20 那样"框自己走一套时间"。
//!    `entity_outline` 只负责"发现"：看见一只新怪就把它登记进表，位置仍交给 tick。
//! 3. **消失**靠 `handle.residency`：实体一被移出世界（打死、卸载、换 id）立刻
//!    丢条目；另外只画最近 3 tick 读到过位置的条目，最迟 150ms 内框一定没。
//! 4. **近战自动攻击**：每 tick 扳视线，每 12 刻点一次 `key.attack`（原版先算准星
//!    命中再处理输入，所以转向必须排在点击之前）。
//! 5. **远程辅助**：手里拿着弓 / 弩 / 三叉戟时，按原版抛物线（重力 0.05、阻尼
//!    0.99）反解俯仰角，带目标移动提前量，并把预测弹道和落点画出来。
//!
//! 0.11.0（Easy_PVE）：右上角那两颗浮动按钮（自动攻击 / PVP）连同拖动、触屏
//! 与鼠标命中一起删掉 —— 开关只走模组设置界面那一套 GUI 菜单，画面上不再压按钮。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{LazyLock, Mutex};

use mod_api::{
    ClientAttackTargetEvent, ClientHost, ClientTargeting, EntityEnteringSectionEvent,
    EntityOutlineEvent, EntityRef, EntitySizeEvent, Flow, GuiRenderPostEvent, Hand, HostSide,
    Registrar, SettingSpec, SubmitCustomGeometryEvent, WorldDepth, WorldLine,
};

use crate::chest;
use crate::flight;

/// 飞行战斗：索敌半径（格）与落刀距离（格）。落刀按原版触及距离，远了点了也白点。
const FLY_LOCK: f64 = 20.0;
const FLY_REACH: f64 = 3.0;

/// 高亮/画框的距离（格 = 米）。一次只处理 50 米内的。
pub(crate) const HRANGE_MIN: f64 = 16.0;
pub(crate) const HRANGE_MAX: f64 = 50.0;
const HRANGE_DEFAULT: f64 = 50.0;
/// 自动攻击的距离（格，按到怪物身体表面的距离算）。
pub(crate) const ATK_MIN: f64 = 2.0;
pub(crate) const ATK_MAX: f64 = 4.5;
const ATK_DEFAULT: f64 = 3.0;
/// 远程辅助瞄准的距离。
pub(crate) const RRANGE_MIN: f64 = 8.0;
pub(crate) const RRANGE_MAX: f64 = 64.0;
const RRANGE_DEFAULT: f64 = 32.0;
/// 两次自动左键之间隔多少 tick。12 刻 = 0.6 秒，正好是一次满蓄力。
const ATK_PERIOD: u32 = 12;
/// 只画最近这么多 tick 读到过位置的条目（3 刻 = 150ms）。
const FRESH: u32 = 3;
/// 拿不到碰撞箱、只能靠位置兜底时，多久没被绘制钩子看到就不再信它（40 刻 = 2 秒）。
const GHOST_TICKS: u32 = 40;
const MAX_TRACKED: usize = 160;
const KIND_BUDGET: usize = 32;
const PENDING_MAX: usize = 1024;
/// 一帧最多画几个框（12 条线一个）：按距离由近到远取前 10 个。
const MAX_BOXES: usize = 10;
/// 视线探测余量：命中点比目标近这么多格，就算被方块挡住。
const LOS_MARGIN: f64 = 0.6;
/// 视角平滑：每 tick 最多转多少度（20 tick/秒，25° ≈ 500°/秒）。
pub(crate) const TURN_MIN: f64 = 5.0;
pub(crate) const TURN_MAX: f64 = 60.0;
const TURN_DEFAULT: f64 = 25.0;
/// 目标角度和当前视角差小于这个值就不动（防微抖）。0.35° 在 30 米外只有 18 厘米。
const DEAD_ZONE: f32 = 0.35;
/// 跳劈：起跳后至少要过这么多 tick 才允许出手（避开上升段）。
const JUMP_MIN: u32 = 3;
/// 跳劈流程最长这么多 tick，超过就重来（防止卡在"已经起跳"的状态里）。
const JUMP_MAX: u32 = 30;
const INFLATE: f64 = 0.006;
/// 发光色（24 位，`entity_outline` 不吃 alpha）。
const GLOW: u32 = 0x00FF3B30;
/// 描边框（32 位 0xAARRGGBB）。
const BOX: u32 = 0xFFFF_3B30u32;
/// 预测弹道 / 落点。
const ARC: u32 = 0xFFFF_C24Au32;
/// 0.9.29：预判点（箭到达时目标该在的位置），比弹道亮一档的黄色。
const LEAD: u32 = 0xFF_FFE9_5Cu32;
const COLOR_HUD: u32 = 0xFFFF_B4A8u32;
/// 眼睛高度，用来算"离它的身体多远"。
const EYE: f64 = 1.62;
/// 原版箭的物理：每 tick 先走速度，再减 0.05 重力，最后整体乘 0.99 阻尼。
const GRAVITY: f64 = 0.05;
const DRAG: f64 = 0.99;
const SIM_MAX: usize = 240;

/// 敌对生物名单（去掉 `minecraft:` 前缀）。只收会主动打人的；
/// 猪灵、僵尸猪灵这种"不惹就不动手"的不算，免得站在堡垒里自动开战。
const HOSTILES: &[(&str, &str)] = &[
    ("zombie", "僵尸"),
    ("zombie_villager", "僵尸村民"),
    ("husk", "尸壳"),
    ("drowned", "溺尸"),
    ("skeleton", "骷髅"),
    ("stray", "流浪者"),
    ("bogged", "沼泽骸骨"),
    ("wither_skeleton", "凋灵骷髅"),
    ("creeper", "苦力怕"),
    ("spider", "蜘蛛"),
    ("cave_spider", "洞穴蜘蛛"),
    ("silverfish", "蠹虫"),
    ("endermite", "末影螨"),
    ("slime", "史莱姆"),
    ("magma_cube", "岩浆怪"),
    ("witch", "女巫"),
    ("pillager", "掠夺者"),
    ("vindicator", "卫道士"),
    ("evoker", "唤魔者"),
    ("illusioner", "幻术师"),
    ("ravager", "劫掠兽"),
    ("vex", "恼鬼"),
    ("phantom", "幻翼"),
    ("ghast", "恶魂"),
    ("blaze", "烈焰人"),
    ("wither", "凋灵"),
    ("ender_dragon", "末影龙"),
    ("guardian", "守卫者"),
    ("elder_guardian", "远古守卫者"),
    ("shulker", "潜影贝"),
    ("hoglin", "疣猪兽"),
    ("zoglin", "僵尸疣猪兽"),
    ("piglin_brute", "猪灵蛮兵"),
    ("warden", "监守者"),
    ("breeze", "旋风人"),
    ("creaking", "嘎枝"),
];

/// 0.12.7：中立/被动生物名单（只在打开「锁定中立生物」后参与锁定；
/// 村民、流浪商人、雪傀儡、悦灵这些不主动招惹的友方 NPC 不收，免得误伤）。
const NEUTRALS: &[(&str, &str)] = &[
    ("cow", "牛"),
    ("mooshroom", "哞菇"),
    ("pig", "猪"),
    ("sheep", "绵羊"),
    ("chicken", "鸡"),
    ("rabbit", "兔子"),
    ("horse", "马"),
    ("donkey", "驴"),
    ("mule", "骡子"),
    ("llama", "羊驼"),
    ("trader_llama", "行商羊驼"),
    ("cat", "猫"),
    ("wolf", "狼"),
    ("ocelot", "豹猫"),
    ("fox", "狐狸"),
    ("panda", "熊猫"),
    ("polar_bear", "北极熊"),
    ("bee", "蜜蜂"),
    ("parrot", "鹦鹉"),
    ("bat", "蝙蝠"),
    ("turtle", "海龟"),
    ("armadillo", "犰狳"),
    ("sniffer", "嗅探兽"),
    ("goat", "山羊"),
    ("camel", "骆驼"),
    ("frog", "青蛙"),
    ("tadpole", "蝌蚪"),
    ("axolotl", "美西螈"),
    ("dolphin", "海豚"),
    ("squid", "鱿鱼"),
    ("glow_squid", "发光鱿鱼"),
    ("cod", "鳕鱼"),
    ("salmon", "鲑鱼"),
    ("tropical_fish", "热带鱼"),
    ("pufferfish", "河豚"),
    ("strider", "炽足兽"),
    ("enderman", "末影人"),
    ("piglin", "猪灵"),
    ("zombified_piglin", "僵尸猪灵"),
    ("iron_golem", "铁傀儡"),
    ("snow_golem", "雪傀儡"),
];

/// 手里这把东西的出手速度（格/tick）；`None` 说明不是远程武器。
/// id 只解析一次，之后每 tick 只做几次身份比较。
fn ranged_items() -> &'static [(mod_api::Identifier, f64)] {
    static ITEMS: LazyLock<Vec<(mod_api::Identifier, f64)>> = LazyLock::new(|| {
        [("minecraft:bow", 3.0), ("minecraft:crossbow", 3.15), ("minecraft:trident", 2.5)]
            .into_iter()
            .filter_map(|(id, speed)| Some((mod_api::Identifier::parse(id).ok()?, speed)))
            .collect()
    });
    &ITEMS
}

#[derive(Clone)]
struct Tracked {
    id: u32,
    handle: EntityRef,
    /// 这一 tick 的碰撞箱（最低角 / 最高角），来自 `entity.bounding_box`。
    lo: [f64; 3],
    hi: [f64; 3],
    /// 上一 tick 的碰撞箱（画框时按 `partial_tick` 在两组角之间插值）。
    prev_lo: [f64; 3],
    prev_hi: [f64; 3],
    kind: &'static str,
    name: &'static str,
    /// 0.9.25：玩家目标的名字（怪物是 `None`）。玩家名字不是静态串，只能存一份 String。
    pname: Option<String>,
    /// 最近一次读到位置的 tick。
    fresh: u32,
    /// 最近一次真的动了（箱子发生变化）的 tick。
    moved: u32,
    /// 最近一次被 `entity_outline` 画到的 tick（= 客户端世界里真的还有它）。
    seen: u32,
    /// 0.12.7：这条是不是中立/被动生物（关闭「锁定中立生物」时要整条丢掉）。
    neutral: bool,
    /// 0.9.29：每 tick 的速度估计（格 / tick），由碰撞箱中心的位移做指数平滑得到。
    /// 客户端读不到别的实体的真实速度（`entity_velocity` 给的是服务器最后同步的
    /// lerpMotion，怪跑起来基本是 0），所以只能自己从位置差分里估。
    vel: [f64; 3],
}

/// 远程解算结果：给 tick 用来扳视角，给渲染用来画弹道。
#[derive(Clone, Default)]
struct Ranged {
    yaw: f32,
    pitch: f32,
    arc: Vec<[f64; 3]>,
    /// 弹道落点（最后一 tick 的位置）。
    impact: [f64; 3],
    /// 0.9.29：实际瞄准的那个预判点（目标当前位置 + 速度 × 飞行时间）。
    aim: [f64; 3],
    /// 预判点离目标现在的位置有多远（格），HUD 里显示"提前 X.Xm"。
    lead: f64,
    name: String,
    note: String,
}

static TRACKED: LazyLock<Mutex<Vec<Tracked>>> = LazyLock::new(|| Mutex::new(Vec::new()));
static PENDING: LazyLock<Mutex<Vec<(EntityRef, [f64; 3])>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));
/// 实体 id → 种类（查一次类型就记住）：不是目标、敌对生物、其他玩家。
static KNOWN: LazyLock<Mutex<HashMap<u32, u8>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
const K_NONE: u8 = 0;
const K_MOB: u8 = 1;
/// 0.9.25：其他玩家（pvp 关掉时留在表里但不参与目标选择）。
const K_PLAYER: u8 = 2;
/// 0.12.7：中立/被动生物（名单单独存在 `NEUTRAL_META`，方便开关切换后重新登记）。
const K_NEUTRAL: u8 = 3;
static NEUTRAL_META: LazyLock<Mutex<HashMap<u32, (&'static str, &'static str)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
/// 实体 id → (宽, 高)，来自 `entity_size`；没有登记的用默认 0.6 × 1.8。
static SIZES: LazyLock<Mutex<HashMap<u32, [f32; 2]>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
/// 这一 tick 是我们自己点的那一下左键（`client_attack_target` 里只认这一次）。
static OUR_CLICK: AtomicBool = AtomicBool::new(false);
/// 强制锁定目标时临时覆盖的客户端 targeting：记录原设置和发生 tick，
/// 攻击事件消费后立刻还原，没消费就最迟两 tick 后自动还原。
static SAVED_TARGETING: LazyLock<Mutex<Option<(ClientTargeting, u32)>>> =
    LazyLock::new(|| Mutex::new(None));
/// 远程解算缓存（每 4 tick 重算一次，其余 tick 沿用）。
static RANGED: LazyLock<Mutex<Ranged>> = LazyLock::new(|| Mutex::new(Ranged::default()));
/// 这一 tick 真正该亮、该画框的 10 只（按距离由近到远，最多 `MAX_BOXES` 个 id）。
/// 发光和框都只认这张表，所以"高亮几个"和"画几个框"永远一致。
static NEAREST: LazyLock<Mutex<Vec<u32>>> = LazyLock::new(|| Mutex::new(Vec::new()));
/// 跳劈流程已经走到第几 tick（0 = 没在跳）。
static JUMP: AtomicU32 = AtomicU32::new(0);
/// 自己的实体 id（tick 里记下，渲染钩子拿来排除自己，省一次 `local_player`）。
static ME_ID: AtomicU32 = AtomicU32::new(0);

fn lock<T>(mutex: &'static Mutex<T>) -> std::sync::MutexGuard<'static, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn clear() {
    lock(&TRACKED).clear();
    lock(&PENDING).clear();
    lock(&KNOWN).clear();
    lock(&NEUTRAL_META).clear();
    lock(&SIZES).clear();
    *lock(&RANGED) = Ranged::default();
    OUR_CLICK.store(false, Ordering::Relaxed);
    *lock(&SAVED_TARGETING) = None;
    ME_ID.store(0, Ordering::Relaxed);
    // 0.9.32：换世界后第一刀立刻就能出，等待横砍就绪也清掉。
    NEXT_SWING.store(0, Ordering::Relaxed);
    PVP_GUARD.store(false, Ordering::Relaxed);
}

/// `minecraft:zombie` → `Some(("zombie", "僵尸"))`；不认识的不算敌对。
fn classify_hostile(kind: &str) -> Option<(&'static str, &'static str)> {
    let short = kind.strip_prefix("minecraft:").unwrap_or(kind);
    HOSTILES.iter().find(|(id, _)| *id == short).copied()
}

/// `minecraft:enderman` → `Some(("enderman", "末影人"))`；中立/被动生物名单。
fn classify_neutral(kind: &str) -> Option<(&'static str, &'static str)> {
    let short = kind.strip_prefix("minecraft:").unwrap_or(kind);
    NEUTRALS.iter().find(|(id, _)| *id == short).copied()
}

pub fn register(r: &mut dyn Registrar) {
    let _ = r.register_setting(
        SettingSpec::toggle("hostile", "敌对生物红色高亮", false)
            .tooltip("贴身靠近的敌对生物整只发出红光（穿墙可见）。只改本机画面，服务端和别人看不到。"),
    );
    let _ = r.register_setting(
        SettingSpec::toggle("hbox", "敌对生物穿墙框", false)
            .tooltip("再给它们套一圈细红框，跟着这一帧画出来的实体走。"),
    );
    let _ = r.register_setting(
        SettingSpec::toggle("neutral", "锁定中立生物（动物/末影人等）", false)
            .tooltip("打开后，动物、末影人、猪灵等中立/被动生物也会被自动攻击、远程瞄准和高亮当成目标（村民/流浪商人/悦灵除外）。默认关，避免误伤农场里的动物。"),
    );
    let _ = r.register_setting(
        SettingSpec::range(
            "hrange",
            "敌对高亮距离（格/米）",
            HRANGE_MIN,
            HRANGE_MAX,
            4.0,
            HRANGE_DEFAULT,
        )
        .tooltip("一次只处理这个距离内的敌对生物：框、统计、自动攻击都不会超出。默认 50 米，一帧最多画 10 个框（按距离由近到远）。"),
    );
    let _ = r.register_setting(
        SettingSpec::toggle("atk", "靠近敌对生物自动攻击", false)
            .tooltip("有敌对生物走进攻击距离时自动按左键。走的是原版那一下攻击，距离、遮挡、冷却都由引擎判定。"),
    );
    let _ = r.register_setting(
        SettingSpec::toggle("pvp", "多人 PVP（其他玩家也算目标）", false).tooltip(
            "开：别的玩家也进红框/高亮/自动攻击/跳劈/远程辅助的目标表，和朋友在多人服里对打用。关：只打怪物。自己永远排除；同队判定读不到（只在服务端有），所以队友也会被当成目标，对打前先关掉或站远点。",
        ),
    );
    let _ = r.register_setting(
        SettingSpec::range("atkrange", "自动攻击距离（格）", ATK_MIN, ATK_MAX, 0.1, ATK_DEFAULT)
            .tooltip("离怪物身体表面多近才出手。超过原版手长（约 3 格）的距离会被引擎自己拒掉。"),
    );
    let _ = r.register_setting(
        SettingSpec::toggle("aim", "出手前对准目标", false).tooltip(
            "原版只认准星上的实体，所以自动攻击必须先对准。默认是静默对准：\n只在这一 tick 里把本地视角扳到目标、点完立刻扳回来，玩家看到的视野一点不动。",
        ),
    );
    let _ = r.register_setting(
        SettingSpec::toggle("aimview", "瞄准时真的转动视野", false).tooltip(
            "开：老行为，视角会被拖着转向怪物（每 tick 最多转「每 tick 最大转角」那么多），\n连续动画看得出扭头。关：静默对准 —— 只改本 tick 内的一次性角度，屏幕上不动。\n注意：玩家模型朝向和视野在客户端是同一个 yaw，没有接口能只转模型不转视野，\n所以「只转模型」这件事做不了，这里是「都不转、但照样打得中」。",
        ),
    );
    let _ = r.register_setting(
        SettingSpec::toggle("ranged", "远程武器辅助瞄准", false)
            .tooltip("手里拿着弓 / 弩 / 三叉戟时，按原版抛物线（重力 0.05、阻尼 0.99）自动抬高准星并带目标移动提前量。按满蓄力算。"),
    );
    let _ = r.register_setting(
        SettingSpec::range(
            "rrange",
            "远程辅助距离（格）",
            RRANGE_MIN,
            RRANGE_MAX,
            1.0,
            RRANGE_DEFAULT,
        )
        .tooltip("超过这个距离不再自动解算（太远的抛物线误差大，还容易打到别的东西）。"),
    );
    let _ = r.register_setting(
        SettingSpec::toggle("rmark", "画出预测弹道和落点", false)
            .tooltip("按当前解算画一条橙色预测弧线，落点画一个小十字。"),
    );
    let _ = r.register_setting(
        SettingSpec::toggle("smooth", "视角平滑（防抽搐）", false)
            .tooltip("自动瞄准不再把视角瞬间搬到目标上，而是每 tick 最多转一个固定角度，像人甩鼠标那样追过去；角度差很小的时候完全不动。关掉就是瞬移，会抖。"),
    );
    let _ = r.register_setting(
        SettingSpec::range("turn", "每 tick 最大转角（度）", TURN_MIN, TURN_MAX, 1.0, TURN_DEFAULT)
            .tooltip("20 tick = 1 秒，25 度/刻约等于 500 度/秒。越小越稳、追上目标越慢；近战 3 格以内 15 也够用。"),
    );
    let _ = r.register_setting(
        SettingSpec::toggle("crit", "近战跳劈打暴击", false)
            .tooltip("靠近敌人时先起跳，等落到下落段再出手 —— 原版这一下算暴击（1.5 倍伤害 + 击退）。疾跑中原地起跳不算暴击，想稳定暴击就先松开疾跑。"),
    );
}

/// `entity_entering_section`：只借这一格位置，分类留到 tick 里做。
pub fn entered(host: &HostSide<'_>, event: &mut EntityEnteringSectionEvent) {
    let Some(pos) = entity_pos(host, event.entity) else {
        return;
    };
    if pos[0].is_nan() || pos[1].is_nan() || pos[2].is_nan() {
        return;
    }
    let cfg = chest::cfg();
    if !cfg.hostile && !cfg.atk && !cfg.ranged && !cfg.neutral {
        return;
    }
    let mut pending = lock(&PENDING);
    if pending.len() < PENDING_MAX {
        pending.push((event.entity, pos));
    }
}

/// `HostSide` 里的宿主是 `&mut dyn …Host`，要用两次解引用才拿得到 `&dyn Host`。
fn entity_pos(host: &HostSide<'_>, entity: EntityRef) -> Option<[f64; 3]> {
    match host {
        HostSide::Client(h) => entity.position(&**h),
        HostSide::Server(h) => entity.position(&**h),
    }
}

/// `entity_size`：记下宽高，画框时才不会把蜘蛛画成 1.8 格高。
pub fn sized(_host: &dyn mod_api::Host, event: &mut EntitySizeEvent<'_>) {
    let mut sizes = lock(&SIZES);
    if sizes.len() >= 2048 {
        sizes.clear();
    }
    sizes.insert(event.entity.id(), [event.size[0], event.size[1]]);
}

fn upsert(
    id: u32,
    handle: EntityRef,
    pos: [f64; 3],
    kind: &'static str,
    name: &'static str,
    pname: Option<String>,
    neutral: bool,
    ticks: u32,
) {
    let (lo, hi) = box_from(pos, id);
    let mut tracked = lock(&TRACKED);
    if let Some(entry) = tracked.iter_mut().find(|entry| entry.id == id) {
        set_box(entry, lo, hi, ticks);
        if pname.is_some() && entry.pname.is_none() {
            entry.pname = pname;
        }
        entry.fresh = ticks;
        return;
    }
    if tracked.len() >= MAX_TRACKED {
        if let Some((index, _)) = tracked.iter().enumerate().min_by_key(|(_, entry)| entry.fresh) {
            tracked.swap_remove(index);
        }
    }
    tracked.push(Tracked {
        id,
        handle,
        lo,
        hi,
        prev_lo: lo,
        prev_hi: hi,
        kind,
        name,
        pname,
        neutral,
        fresh: ticks,
        moved: ticks,
        seen: ticks,
        vel: [0.0; 3],
    });
}

/// 0.9.29：换掉一条目标的箱子，并用中心位移更新速度估计（格 / tick）。
///
/// 客户端读不到别的实体的真实速度，只能这样差分：静止时按 0.82 衰减（一个
/// 突然停下的怪 5 刻内残速就没了），动起来用 0.6 旧 + 0.4 新的平滑（单刻抖动
/// 压得掉，两刻就收敛到真实速度）；一步超过 3 格当传送，速度直接清零。
fn set_box(entry: &mut Tracked, lo: [f64; 3], hi: [f64; 3], ticks: u32) {
    if entry.lo == lo && entry.hi == hi {
        entry.vel = [
            entry.vel[0] * 0.82,
            entry.vel[1] * 0.82,
            entry.vel[2] * 0.82,
        ];
        return;
    }
    let from = box_centre(entry.lo, entry.hi);
    let to = box_centre(lo, hi);
    let d = [to[0] - from[0], to[1] - from[1], to[2] - from[2]];
    let mag2 = d[0] * d[0] + d[1] * d[1] + d[2] * d[2];
    if mag2 <= 9.0 {
        entry.vel = [
            entry.vel[0] * 0.6 + d[0] * 0.4,
            entry.vel[1] * 0.6 + d[1] * 0.4,
            entry.vel[2] * 0.6 + d[2] * 0.4,
        ];
    } else {
        entry.vel = [0.0; 3];
    }
    entry.prev_lo = entry.lo;
    entry.prev_hi = entry.hi;
    entry.lo = lo;
    entry.hi = hi;
    entry.moved = ticks;
}

/// 由"脚底坐标 + 登记的尺寸"拼一个箱子（拿不到 `bounding_box` 时的兜底）。
fn box_from(pos: [f64; 3], id: u32) -> ([f64; 3], [f64; 3]) {
    let (w, h) = size_of(id);
    let half = f64::from(w) * 0.5;
    (
        [pos[0] - half, pos[1], pos[2] - half],
        [pos[0] + half, pos[1] + f64::from(h), pos[2] + half],
    )
}

fn box_centre(lo: [f64; 3], hi: [f64; 3]) -> [f64; 3] {
    [
        (lo[0] + hi[0]) * 0.5,
        (lo[1] + hi[1]) * 0.5,
        (lo[2] + hi[2]) * 0.5,
    ]
}

/// 眼睛到箱子表面的距离（点在箱子里就是 0）。
fn box_edge(eye: [f64; 3], lo: [f64; 3], hi: [f64; 3]) -> f64 {
    let cx = eye[0].clamp(lo[0], hi[0]);
    let cy = eye[1].clamp(lo[1], hi[1]);
    let cz = eye[2].clamp(lo[2], hi[2]);
    let dx = eye[0] - cx;
    let dy = eye[1] - cy;
    let dz = eye[2] - cz;
    (dx * dx + dy * dy + dz * dz).sqrt()
}

/// 0.11.6：自动出手能不能动手的判断。原来直接用 `host.playing()`；有的宿主
/// 版本里开着触屏 HUD 等半透明层时它就是 false，结果整个战斗辅助不动。改成：
/// playing() 为真，或者"本地玩家在 + 没有界面标题 + 没开模组屏幕"也算能出手。
fn can_act(host: &dyn ClientHost) -> bool {
    host.playing()
        || (host.local_player().is_some()
            && host.screen_title().is_none()
            && host.mod_screen().is_none())
}

/// 目标显示名：玩家是「玩家 名字」，怪物直接用中文名。
fn label(name: &'static str, pname: &Option<String>) -> String {
    match pname {
        Some(p) if p.is_empty() => format!("玩家 {name}"),
        Some(p) => format!("玩家 {p}"),
        None => name.to_string(),
    }
}

/// 每个客户端 tick：拉新句柄、分类、刷新位置，然后近战出手 / 远程解算。
pub fn tick(host: &mut dyn ClientHost) {
    let ticks = chest::ticks();
    // 自动攻击临时强制选中的目标：点击被消费（OUR_CLICK 归 false）或超过两 tick
    // 还没消费，就把准星还原，平时不干预玩家自己的瞄准。
    {
        let mut slot = lock(&SAVED_TARGETING);
        let restore = slot.as_ref().is_some_and(|(_, at)| {
            !OUR_CLICK.load(Ordering::Relaxed) || ticks.wrapping_sub(*at) >= 2
        });
        if restore {
            if let Some((saved, _)) = slot.take() {
                host.set_targeting(saved);
            }
        }
    }
    if ticks == 0 {
        return;
    }
    if ticks == 1 {
        clear();
        flight::reset_notes();
        crate::auto::reset();
        return;
    }
    let cfg = chest::cfg();
    // 飞行战斗不走设置里的开关，它自己判断（飞行中 + 移动中）。
    let flyfight = flight::combat(host as &dyn ClientHost);
    if !cfg.hostile && !cfg.atk && !cfg.ranged && !flyfight && !cfg.neutral {
        if ticks % 20 == 0 {
            clear();
        }
        return;
    }
    let Some(me) = host.local_player().map(|p| p.entity().id()) else {
        return;
    };
    ME_ID.store(me, Ordering::Relaxed);

    // 1) 分类这一 tick 收到的新句柄。类型查询最贵，每 tick 只做 KIND_BUDGET 次；
    // 这一 tick 没轮到的新句柄要放回队列，不能丢（以前直接丢弃，导致刚进区块的
    // 小体型动物永远等不到分类、自动锁定找不到）。
    let pending: Vec<(EntityRef, [f64; 3])> = {
        let mut p = lock(&PENDING);
        std::mem::take(&mut *p)
    };
    let mut budget = KIND_BUDGET;
    let mut leftover: Vec<(EntityRef, [f64; 3])> = Vec::new();
    for (handle, pos) in pending {
        let id = handle.id();
        if id == me {
            continue;
        }
        let cached = lock(&KNOWN).get(&id).copied();
        match cached {
            Some(K_NONE) => continue,
            Some(K_NEUTRAL) => {
                if !cfg.neutral {
                    continue;
                }
                let existing = lock(&TRACKED)
                    .iter()
                    .find(|entry| entry.id == id)
                    .map(|entry| (entry.kind, entry.name, entry.pname.clone()));
                if let Some((kind, name, pname)) = existing {
                    upsert(id, handle, pos, kind, name, pname, true, ticks);
                } else if let Some((kind, name)) = lock(&NEUTRAL_META).get(&id).copied() {
                    upsert(id, handle, pos, kind, name, None, true, ticks);
                }
                continue;
            }
            Some(_) => {
                let existing = lock(&TRACKED)
                    .iter()
                    .find(|entry| entry.id == id)
                    .map(|entry| (entry.kind, entry.name, entry.pname.clone()));
                if let Some((kind, name, pname)) = existing {
                    upsert(id, handle, pos, kind, name, pname, false, ticks);
                }
                continue;
            }
            None => {}
        }
        if budget == 0 {
            leftover.push((handle, pos));
            continue;
        }
        budget -= 1;
        let kind_id = handle.kind(host).map(|kind| kind.id(host));
        let hostile_found = kind_id.as_deref().and_then(classify_hostile);
        let neutral_found = if hostile_found.is_none() {
            kind_id.as_deref().and_then(classify_neutral)
        } else {
            None
        };
        let is_player = hostile_found.is_none()
            && neutral_found.is_none()
            && kind_id.as_deref() == Some("minecraft:player");
        {
            let mut known = lock(&KNOWN);
            if known.len() < 2048 {
                known.insert(
                    id,
                    if hostile_found.is_some() {
                        K_MOB
                    } else if neutral_found.is_some() {
                        K_NEUTRAL
                    } else if is_player {
                        K_PLAYER
                    } else {
                        K_NONE
                    },
                );
            }
        }
        if let Some((kind, name)) = neutral_found {
            {
                let mut meta = lock(&NEUTRAL_META);
                if meta.len() < 2048 {
                    meta.insert(id, (kind, name));
                }
            }
            if cfg.neutral {
                upsert(id, handle, pos, kind, name, None, true, ticks);
            }
        } else if let Some((kind, name)) = hostile_found {
            upsert(id, handle, pos, kind, name, None, false, ticks);
        } else if is_player && cfg.pvp {
            // 0.9.25：玩家也进目标表。看不见的玩家（背后/视野外）只有这一条路能登记。
            let name = handle.name(host).unwrap_or_default();
            upsert(id, handle, pos, "player", "玩家", Some(name), false, ticks);
        }
    }

    if !leftover.is_empty() {
        let mut p = lock(&PENDING);
        let room = PENDING_MAX.saturating_sub(p.len());
        if room > 0 {
            let keep = leftover.len().min(room);
            leftover.truncate(keep);
            // 放回队首，下一 tick 优先处理这些还没分类的。
            leftover.append(&mut *p);
            *p = leftover;
        }
    }

    // 2) 每 tick 刷一遍碰撞箱；读不到超过 3 刻（打死、卸载、换 id）就丢掉条目。
    {
        let mut tracked = lock(&TRACKED);
        tracked.retain_mut(|entry| {
            // 0.9.25：pvp 关掉就把玩家目标整个丢掉，不再白花查询。
            if entry.pname.is_some() && !cfg.pvp {
                return false;
            }
            if entry.neutral && !cfg.neutral {
                return false;
            }
            match entry.handle.bounding_box(host) {
                Some([lo, hi]) => {
                    set_box(entry, lo, hi, ticks);
                    entry.fresh = ticks;
                }
                None => {
                    // 客户端不保留碰撞箱的种类（末影龙、展示体、标记）退回位置 + 尺寸。
                    // 但句柄还在、位置却一直回旧快照这种情况是有的（潜影贝挪窝后
                    // 原地那块残框就是它），所以这条兜底只认"最近还被真的画到过"：
                    // GHOST_TICKS 之内没进过绘制钩子就当它不存在。
                    if ticks.wrapping_sub(entry.seen) > GHOST_TICKS {
                        return false;
                    }
                    match entry.handle.position(host) {
                        Some(pos) => {
                            let (lo, hi) = box_from(pos, entry.id);
                            set_box(entry, lo, hi, ticks);
                            entry.fresh = ticks;
                        }
                        None => return ticks.wrapping_sub(entry.fresh) <= FRESH,
                    }
                }
            }
            true
        });
    }

    // 2.5) 只留最近的 10 只：发光和框都认这张表（一个 tick 算一次，纯内存）。
    {
        let mut near = lock(&NEAREST);
        near.clear();
        if cfg.hostile || cfg.hbox {
            for target in within(host as &dyn ClientHost, cfg.hrange)
                .into_iter()
                .take(MAX_BOXES)
            {
                near.push(target.handle.id());
            }
        }
    }

    // 3.5) 飞行战斗：飞着并且在移动时，视角自动吸到最近的生物，进了触及距离就落刀。
    // 只打生物；玩家那条仍然走原来的 PVP 逻辑（飞行时不接管，免得在空中误伤）。
    if flyfight {
        if let Some(target) = nearest(host as &dyn ClientHost, FLY_LOCK) {
            if !target.is_player {
                let saved = hit_aim(host, &cfg, target.centre);
                if target.dist <= FLY_REACH && ticks % ATK_PERIOD == 0 {
                    click(host, target.handle, &target.name, target.dist);
                }
                unaim(host, saved);
            }
        }
        return;
    }

    // 3) 手里是远程武器就做弹道解算，否则走原来的近战自动攻击。
    let speed = ranged_weapon(host);
    // 0.9.32：PVP 里剑/斧的这一刀还没就绪 —— 记下"还在等横砍就绪"。
    PVP_GUARD.store(pvp_guard(host, &cfg), Ordering::Relaxed);
    if cfg.ranged && speed.is_some() {
        // 每 2 tick 重算一次（移动目标每刻都在换预判点）；没有弹道
        //（刚拿出来 / 目标全被挡住）就每 tick 重试。
        if ticks % 2 == 0 || lock(&RANGED).arc.is_empty() {
            solve_ranged(host, speed.unwrap_or(3.0), cfg.rrange);
        }
        let shot = lock(&RANGED).clone();
        if shot.yaw != 0.0 || shot.pitch != 0.0 {
            turn_to(
                host,
                shot.yaw,
                shot.pitch,
                cfg.smooth,
                cfg.turn as f32,
            );
        }
        return;
    }
    if !lock(&RANGED).arc.is_empty() {
        *lock(&RANGED) = Ranged::default();
    }

    if cfg.atk && can_act(host) {
        if let Some(target) = nearest(host, cfg.atkrange) {
            let centre = target.centre;
            let dist = target.dist;
            let name = target.name.clone();
            // 只隔着一层墙就不出手（12 刻才轮到一次视线探测）。
            // 只有"要扳视线"时才探 —— 视线探测本身也要转一下视角。
            let clear = if cfg.aim {
                eye_of(host as &dyn ClientHost)
                    .map(|eye| line_clear(host, eye, &target))
                    .unwrap_or(true)
            } else {
                true
            };
            let saved = if cfg.aim && clear {
                hit_aim(host, &cfg, centre)
            } else {
                None
            };
            if clear {
                // 0.9.32：PVP 里对玩家用剑/斧 —— 只有"横砍就绪"才落刀。
                // 没就绪就一刀也不出，等下一 tick 再来。
                // 关掉 PVP、或者目标是怪物/敌对生物：不吃这条限制，还是原来的节奏。
                let gate = if target.is_player && cfg.pvp {
                    main_hand_delay(host)
                } else {
                    None
                };
                match gate {
                    Some(delay) if !swing_ready(ticks) => {
                        if !PVP_GUARD.swap(true, Ordering::Relaxed) {
                            note(format!("等横砍就绪（{delay} 刻一刀）"));
                        }
                    }
                    Some(_) => {
                        PVP_GUARD.store(false, Ordering::Relaxed);
                        if cfg.crit {
                            jump_attack(host, ticks, target.handle, &name, dist);
                        } else {
                            click(host, target.handle, &name, dist);
                        }
                    }
                    None => {
                        if cfg.crit {
                            jump_attack(host, ticks, target.handle, &name, dist);
                        } else if ticks % ATK_PERIOD == 0 {
                            click(host, target.handle, &name, dist);
                        }
                    }
                }
            }
            // 静默对准的还原：不管这一 tick 有没有落刀，出来的画面都是原来的朝向。
            unaim(host, saved);
        } else {
            JUMP.store(0, Ordering::Relaxed);
        }
    }
}

/// 打一下原版左键，并告诉 `client_attack_target` 这一下是我们点的。
fn click(host: &mut dyn ClientHost, target: EntityRef, name: &str, dist: f64) {
    // 原版左键靠准星射线选实体，小体型生物（鸡、兔、幼年生物）碰撞箱小，
    // 静默对准晚一帧或角度差一点就会选空。这里用客户端 targeting 直接把它
    // 强制指定成这一下的目标，原版的距离/遮挡/冷却判定照旧。
    let current = host.targeting();
    {
        let mut slot = lock(&SAVED_TARGETING);
        if slot.is_none() {
            *slot = Some((current, chest::ticks()));
        }
    }
    let mut forced = current;
    forced.entity = Some(target);
    host.set_targeting(forced);
    OUR_CLICK.store(true, Ordering::Relaxed);
    match host.click_mapping("key.attack") {
        Ok(()) => {
            // 0.9.32：这一刀落下去了，剑/斧的下一刀从这一刻开始算。
            if let Some(delay) = main_hand_delay(host) {
                NEXT_SWING.store(chest::ticks().wrapping_add(delay), Ordering::Relaxed);
            }
            note(format!("锁定 {name} {dist:.1}m"));
        }
        Err(_) => {
            OUR_CLICK.store(false, Ordering::Relaxed);
            note("click_mapping 被拒");
        }
    }
}

/// 下一刀最早能在哪一刻落下（tick 号）。0 = 立刻可以。
static NEXT_SWING: AtomicU32 = AtomicU32::new(0);

/// 0.9.32：PVP 里剑/斧还在等"横砍就绪" —— 这一刻先不出手。
static PVP_GUARD: AtomicBool = AtomicBool::new(false);

/// 主手剑 / 斧的一刀间隔（刻，含取整）。
///
/// 原版 `Player.getCurrentItemAttackStrengthDelay()` 是 `20 / 攻速`：
/// 剑 1.6 → 12.5 刻（向上取整 13，取 12 只有 96% 蓄力）；
/// 斧 木 0.8 → 25、石/铁 0.9 → 22.2（取 23）、金/钻/下界合金 1.0 → 20。
/// 空手、镐、锹、锄、三叉戟、重锤都不在这条规则里，返回 None。
///
/// 为什么自己算而不用 `player_attack_strength_scale`：那条在 SDK 里是
/// 服务端方法（`horizon-client/src/game/native_player_attack.rs`），
/// 客户端的 `ClientHost` 读回来永远是 None，而出手是在客户端 tick 里点的。
fn main_hand_delay(host: &mut dyn ClientHost) -> Option<u32> {
    static TABLE: LazyLock<Mutex<Vec<(mod_api::ItemKey, u32)>>> =
        LazyLock::new(|| Mutex::new(Vec::new()));
    let held = {
        let player = host.local_player()?;
        let living = host.living(player.entity())?;
        living.hand_item(host, Hand::Main)?.item()
    };
    let mut cache = lock(&TABLE);
    if cache.is_empty() {
        let mut ids: Vec<(String, u32)> = Vec::with_capacity(12);
        for material in ["wooden", "stone", "iron", "golden", "diamond", "netherite"] {
            ids.push((format!("minecraft:{material}_sword"), 13));
            let delay = match material {
                "wooden" => 25,
                "stone" | "iron" => 23,
                _ => 20,
            };
            ids.push((format!("minecraft:{material}_axe"), delay));
        }
        for (id, delay) in ids {
            if let Ok(id) = mod_api::Identifier::parse(&id)
                && let Some(key) = host.item_key(&id)
            {
                cache.push((key, delay));
            }
        }
        // 一个都没解析出来（不在世界里 / 注册表没就绪）：这一轮不接管，下次再试。
        if cache.is_empty() {
            return None;
        }
    }
    cache
        .iter()
        .find(|(key, _)| *key == held)
        .map(|(_, delay)| *delay)
}

/// 这一刀到点了没有。`NEXT_SWING` 是绝对 tick 号，用有符号差值比较，绕开回绕。
fn swing_ready(ticks: u32) -> bool {
    (NEXT_SWING.load(Ordering::Relaxed).wrapping_sub(ticks) as i32) <= 0
}

/// 0.9.32：PVP 打人、主手剑/斧、还没到下一刀 —— 先不出手。
fn pvp_guard(host: &mut dyn ClientHost, cfg: &chest::Cfg) -> bool {
    if !cfg.pvp || !cfg.atk || !can_act(host) {
        return false;
    }
    if main_hand_delay(host).is_none() {
        return false;
    }
    let found = nearest(host as &dyn ClientHost, cfg.atkrange);
    match found {
        Some(target) => target.is_player && !swing_ready(chest::ticks()),
        None => false,
    }
}

/// `is_in_water` / `on_ground` 在 SDK 里都是 **Side: server**（servers 才有），
/// 客户端的 `ClientHost` 读回来是 None。0.9.24 直接信 `is_in_water`，结果在被
/// 当成 false 的水里一直走"起跳→等下落"，正好就是"水下打不到溺尸"。
/// 这里改用客户端也有的 `fluid_heights`（本地玩家是预测值）：水里有深度 > 0
/// 的 minecraft:water 就算在水里。
fn in_water_now(host: &mut dyn ClientHost, entity: EntityRef) -> bool {
    if entity.is_in_water(host).unwrap_or(false) {
        return true;
    }
    match entity.fluid_heights(host) {
        Some(list) => list
            .iter()
            .any(|(fluid, depth)| fluid == "minecraft:water" && *depth > 0.0),
        None => false,
    }
}

/// 跳劈：起跳 → 落到下落段再出手，原版这一下才算暴击（1.5 倍 + 击退）。
///
/// 原版暴击的条件是 `fallDistance > 0 && !onGround && !onClimbable &&
/// !isInWater && !isPassenger`，且疾跑时不算。本 mod 读不到 `fallDistance`，
/// `on_ground` 在客户端也读不到（Side: server），所以用竖直速度当代理：
/// 站在地上时竖直速度接近 0，起跳后先正后负，等到明显为负（下落中）再点。
fn jump_attack(host: &mut dyn ClientHost, ticks: u32, target: EntityRef, name: &str, dist: f64) {
    let Some(player) = host.local_player() else {
        return;
    };
    let entity = player.entity();
    let Some(vy) = entity.velocity(host).map(|v| v[1]) else {
        return;
    };
    // 客户端拿不到 on_ground 时用 |vy| 当代理：站着不动竖直速度≈0
    // （阈值卡得很紧：一旦落到 -0.05 就算"在下落"，不会被误判成站着）。
    let on_ground = entity.on_ground(host).unwrap_or(vy.abs() < 0.03);
    let in_water = in_water_now(host, entity);

    // 水里跳不起来（按跳跃只是上浮，永远等不到"下落"），0.9.23 就是这里
    // 把水下的溺尸卡死了：状态机一直等 vy < -0.05，一刀都不出。
    // 水里直接平砍，节奏和陆地一样。
    if in_water {
        JUMP.store(0, Ordering::Relaxed);
        if ticks % ATK_PERIOD == 0 {
            click(host, target, name, dist);
        }
        return;
    }

    let phase = JUMP.load(Ordering::Relaxed);
    if phase == 0 {
        if on_ground {
            // 站在地上：起跳，下一段等下落。
            if host.click_mapping("key.jump").is_ok() {
                JUMP.store(1, Ordering::Relaxed);
            }
        } else if vy < -0.05 && ticks % ATK_PERIOD == 0 {
            // 已经在空中下落（从高处掉下来 / 跳跃中）：这一下本来就是暴击，直接砍。
            click(host, target, name, dist);
        }
        return;
    }
    let phase = phase + 1;
    JUMP.store(phase, Ordering::Relaxed);
    // 只认"竖直速度明显为负"= 真的在下落，不再额外要求 !on_ground
    //（客户端那一路本来就读不到 on_ground，加上它永远不成立）。
    if vy < -0.05 && phase >= JUMP_MIN {
        JUMP.store(0, Ordering::Relaxed);
        click(host, target, name, dist);
    } else if phase > JUMP_MAX {
        // 跳了却没离地（被方块卡住、刚上岸、梯子上）：归零并按平砍补一刀。
        JUMP.store(0, Ordering::Relaxed);
        if ticks % ATK_PERIOD == 0 {
            click(host, target, name, dist);
        }
    }
}

/// 主手拿的是不是远程武器（是就返回它的出手速度）。
fn ranged_weapon(host: &mut dyn ClientHost) -> Option<f64> {
    let player = host.local_player()?;
    let living = host.living(player.entity())?;
    let stack = living.hand_item(host, Hand::Main)?;
    let held = stack.item();
    for (id, speed) in ranged_items() {
        if host.item_key(id).map(|key| key == held).unwrap_or(false) {
            return Some(*speed);
        }
    }
    None
}

/// 远程解算：带提前量的弹道反解，结果存进 `RANGED` 供扳视角和画线用。
///
/// 0.9.29：提前量改成用**我们自己差出来的速度**（`Target::vel`）。
/// 0.9.21–0.9.28 用的是 `entity.velocity`，而客户端对非本机实体拿到的是服务器
/// 最后同步的 lerpMotion —— 怪一路小跑时这个值基本是 0，于是"提前量"恒为 0，
/// 箭永远打在它身后的空气里，表现就是"一直移动就打不中"。
///
/// 现在：先按当前位置解一次拿到飞行时间 t，再把瞄准点挪到 `centre + vel * t`
/// 重解，来回三轮收敛（移动目标每轮 t 都会变，两轮不够）。
fn solve_ranged(host: &mut dyn ClientHost, speed: f64, rrange: f64) {
    let mut out = Ranged::default();
    let Some(eye) = eye_of(host as &dyn ClientHost) else {
        *lock(&RANGED) = out;
        return;
    };
    // 墙后的不打：按距离由近到远试，第一个视线通得过的当目标。
    let Some(target) = nearest_clear(host, rrange) else {
        *lock(&RANGED) = out;
        return;
    };
    let centre = target.centre;
    let vel = target.vel;

    let mut aim = centre;
    let mut best = None;
    for round in 0..3 {
        let Some((pitch, impact, flight)) = solve_pitch(eye, aim, speed) else {
            break;
        };
        best = Some((pitch, impact, flight, aim));
        if round < 2 {
            aim = [
                centre[0] + vel[0] * flight,
                centre[1] + vel[1] * flight,
                centre[2] + vel[2] * flight,
            ];
        }
    }
    let Some((pitch, impact, _flight, aim)) = best else {
        *lock(&RANGED) = out;
        return;
    };
    let dx = aim[0] - eye[0];
    let dz = aim[2] - eye[2];
    let yaw = (-dx).atan2(dz).to_degrees() as f32;
    let (arc, _, _) = simulate(eye, f64::from(yaw), pitch, speed, horizontal(eye, aim));
    let lead = ((aim[0] - centre[0]).powi(2)
        + (aim[1] - centre[1]).powi(2)
        + (aim[2] - centre[2]).powi(2))
    .sqrt();
    out.yaw = yaw;
    out.pitch = pitch as f32;
    out.arc = arc;
    out.impact = impact;
    out.aim = aim;
    out.lead = lead;
    out.name = target.name.clone();
    let speed_now = (vel[0] * vel[0] + vel[2] * vel[2]).sqrt() * 20.0;
    out.note = format!(
        "{} {:.0}m · 仰角 {:.1}° · 提前 {:.1}m",
        target.name,
        target.dist,
        -pitch,
        lead
    );
    if speed_now >= 0.5 {
        out.note.push_str(&format!("（目标 {speed_now:.1} m/s）"));
    }
    *lock(&RANGED) = out;
}

fn horizontal(a: [f64; 3], b: [f64; 3]) -> f64 {
    let dx = b[0] - a[0];
    let dz = b[2] - a[2];
    (dx * dx + dz * dz).sqrt()
}

/// 按原版箭的物理从 `eye` 沿 `yaw`/`pitch` 走一遍：
/// 返回（每 2 tick 一个采样点的轨迹，越过 `stop` 水平距离的那个点，飞了几个 tick）。
fn simulate(
    eye: [f64; 3],
    yaw: f64,
    pitch: f64,
    speed: f64,
    stop: f64,
) -> (Vec<[f64; 3]>, [f64; 3], f64) {
    let (sin_yaw, cos_yaw) = yaw.to_radians().sin_cos();
    let (sin_pitch, cos_pitch) = pitch.to_radians().sin_cos();
    // 原版视线向量：x = -sin(yaw)cos(pitch)，y = -sin(pitch)，z = cos(yaw)cos(pitch)
    let mut v = [
        -sin_yaw * cos_pitch * speed,
        -sin_pitch * speed,
        cos_yaw * cos_pitch * speed,
    ];
    let mut p = eye;
    let mut arc = Vec::with_capacity(SIM_MAX / 4);
    let mut t = 0usize;
    loop {
        t += 1;
        p = [p[0] + v[0], p[1] + v[1], p[2] + v[2]];
        v[1] -= GRAVITY;
        v = [v[0] * DRAG, v[1] * DRAG, v[2] * DRAG];
        if t % 2 == 0 && arc.len() < 64 {
            arc.push(p);
        }
        if horizontal(eye, p) >= stop || t >= SIM_MAX {
            return (arc, p, t as f64);
        }
    }
}

/// 反解俯仰角：扫一遍角度，取落到目标附近误差最小的那个。
fn solve_pitch(eye: [f64; 3], aim: [f64; 3], speed: f64) -> Option<(f64, [f64; 3], f64)> {
    let stop = horizontal(eye, aim);
    if stop < 1.0 {
        return None;
    }
    let dx = aim[0] - eye[0];
    let dz = aim[2] - eye[2];
    let yaw = (-dx).atan2(dz).to_degrees();
    let err = |p: [f64; 3]| -> f64 {
        let dy = p[1] - aim[1];
        let dh = horizontal(p, aim);
        (dy.abs() * 2.0 + dh).min(1.0e6)
    };
    let mut best: Option<(f64, f64, [f64; 3], f64)> = None;
    let mut pitch = -80.0f64;
    while pitch <= 40.0 {
        let (_, impact, flight) = simulate(eye, yaw, pitch, speed, stop);
        let e = err(impact);
        if best.as_ref().is_none_or(|(b, _, _, _)| e < *b) {
            best = Some((e, pitch, impact, flight));
        }
        pitch += 1.0;
    }
    let (_, coarse, _, _) = best?;
    let mut pitch = coarse - 1.0;
    while pitch <= coarse + 1.0 {
        let (_, impact, flight) = simulate(eye, yaw, pitch, speed, stop);
        let e = err(impact);
        if best.as_ref().is_none_or(|(b, _, _, _)| e < *b) {
            best = Some((e, pitch, impact, flight));
        }
        pitch += 0.1;
    }
    best.map(|(_, pitch, impact, flight)| (pitch, impact, flight))
}

/// 把本地视角扳到目标碰撞箱中心（`set_local_rotation`，随下一次移动包同步）。
fn aim(host: &mut dyn ClientHost, centre: [f64; 3], smooth: bool, step: f32) {
    let Some(eye) = eye_of(host as &dyn ClientHost) else {
        return;
    };
    let dx = centre[0] - eye[0];
    let dy = centre[1] - eye[1];
    let dz = centre[2] - eye[2];
    let horiz = (dx * dx + dz * dz).sqrt();
    let yaw = (-dx).atan2(dz).to_degrees() as f32;
    let pitch = (-dy).atan2(horiz.max(0.001)).to_degrees() as f32;
    turn_to(host, yaw, pitch, smooth, step);
}

/// 出手前的对准。
///
/// 0.11.5：默认是**静默对准** —— 只在当前这一 tick 里把本地视角绝对扳到目标，
/// 调用方点完（或这一 tick 结束前）用 `unaim` 扳回原角度。渲染发生在 tick 之后，
/// 所以屏幕上一点转动都看不到，也就不会再「视野自己转」。
///
/// `aimview` 打开时是 0.9.20 的老行为：平滑地真转过去并留着，能看出扭头。
/// 返回 `Some(原视角)` 表示这次是静默对准、需要还原。
fn hit_aim(
    host: &mut dyn ClientHost,
    cfg: &chest::Cfg,
    centre: [f64; 3],
) -> Option<(f32, f32)> {
    if !cfg.aim {
        return None;
    }
    if cfg.aimview {
        aim(host, centre, cfg.smooth, cfg.turn as f32);
        return None;
    }
    let eye = eye_of(host as &dyn ClientHost)?;
    let saved = read_view(host as &dyn ClientHost)?;
    let dx = centre[0] - eye[0];
    let dy = centre[1] - eye[1];
    let dz = centre[2] - eye[2];
    let horiz = (dx * dx + dz * dz).sqrt();
    let yaw = (-dx).atan2(dz).to_degrees() as f32;
    let pitch = (-dy).atan2(horiz.max(0.001)).to_degrees() as f32;
    if host.set_local_rotation(yaw, pitch).is_err() {
        return None;
    }
    Some(saved)
}

/// 静默对准之后的还原（`None` = 本来没动视野，什么都不做）。
fn unaim(host: &mut dyn ClientHost, saved: Option<(f32, f32)>) {
    if let Some((yaw, pitch)) = saved {
        let _ = host.set_local_rotation(yaw, pitch);
    }
}

/// 本地玩家眼睛的世界坐标。
/// 用宿主给的真实眼位（潜行/游泳/骑乘时眼高不是 1.62，写死会让近战/箭道整体偏高，
/// 小体型生物就会被瞄到头顶外面）。
fn eye_of(host: &dyn ClientHost) -> Option<[f64; 3]> {
    let entity = host.local_player()?.entity();
    if let Some(eye) = entity.eye_position(host) {
        return Some(eye);
    }
    let feet = entity.position(host)?;
    Some([feet[0], feet[1] + EYE, feet[2]])
}

/// 当前视角（yaw, pitch，度）。`camera()` 给的是上一帧提取出来的相机，
/// 也就是渲染这一帧用的那对角度 —— 拿它当"现状"去限速，转向才不会跳。
fn read_view(host: &dyn ClientHost) -> Option<(f32, f32)> {
    let camera = host.camera()?;
    Some((camera.yaw, camera.pitch))
}

/// 把 yaw 的差值折到 [-180, 180]，免得从 179° 转到 -179° 时绕一大圈。
fn wrap_deg(mut d: f32) -> f32 {
    while d > 180.0 {
        d -= 360.0;
    }
    while d < -180.0 {
        d += 360.0;
    }
    d
}

/// 转向：`smooth` 打开时每 tick 最多转 `step` 度（差值小于死区就不动），
/// 关掉就是一次性扳到位（0.9.22 之前的行为，会抖）。
fn turn_to(host: &mut dyn ClientHost, yaw: f32, pitch: f32, smooth: bool, step: f32) {
    let (now_yaw, now_pitch) = read_view(host as &dyn ClientHost).unwrap_or((yaw, pitch));
    if smooth {
        let dy = wrap_deg(yaw - now_yaw);
        let dp = pitch - now_pitch;
        if dy.abs() <= DEAD_ZONE && dp.abs() <= DEAD_ZONE {
            return;
        }
        let step = step.max(1.0);
        let ny = now_yaw + dy.clamp(-step, step);
        let np = now_pitch + dp.clamp(-step, step);
        if host.set_local_rotation(ny, np).is_err() {
            note("转向失败");
        }
    } else if host.set_local_rotation(yaw, pitch).is_err() {
        note("转向失败");
    }
}

/// 0.9.29：一个候选目标。`vel` 是我们自己差出来的速度（格 / tick），
/// 远程解算靠它算提前量 —— 客户端读不到真速度，见 `set_box`。
#[derive(Clone)]
struct Target {
    handle: EntityRef,
    lo: [f64; 3],
    hi: [f64; 3],
    centre: [f64; 3],
    vel: [f64; 3],
    dist: f64,
    name: String,
    /// 0.9.32：这一条是玩家还是怪物。PVP 的"等横砍就绪"只对玩家生效。
    is_player: bool,
}

/// `range` 内的全部目标，按到**碰撞箱表面**的距离从近到远排好。
fn within(host: &dyn ClientHost, range: f64) -> Vec<Target> {
    let Some(eye) = eye_of(host) else {
        return Vec::new();
    };
    let ticks = chest::ticks();
    let cfg = chest::cfg();
    let tracked = lock(&TRACKED);
    let mut list: Vec<Target> = Vec::new();
    for entry in tracked.iter() {
        if ticks.wrapping_sub(entry.fresh) > FRESH {
            continue;
        }
        // 0.9.25：pvp 关掉时玩家目标不参与（发光、框、攻击、瞄准一起消失）。
        if entry.pname.is_some() && !cfg.pvp {
            continue;
        }
        if entry.neutral && !cfg.neutral {
            continue;
        }
        let edge = box_edge(eye, entry.lo, entry.hi);
        if edge > range {
            continue;
        }
        list.push(Target {
            handle: entry.handle,
            lo: entry.lo,
            hi: entry.hi,
            centre: box_centre(entry.lo, entry.hi),
            vel: entry.vel,
            dist: edge,
            name: label(entry.name, &entry.pname),
            is_player: entry.pname.is_some(),
        });
    }
    list.sort_by(|a, b| a.dist.partial_cmp(&b.dist).unwrap_or(std::cmp::Ordering::Equal));
    list
}

/// 离自己最近、且在 `range` 内的目标。
fn nearest(host: &dyn ClientHost, range: f64) -> Option<Target> {
    within(host, range).into_iter().next()
}

/// 视线探测最多试几只：再远就没必要为它一条条射线了。
const LOS_TRIES: usize = 6;

/// 眼睛到目标之间有没有方块挡着。
///
/// 客户端读不到任意坐标的方块（`level.block` 只有服务端那套），但有一件等效的东西：
/// `raycast` 沿**当前视线**打一条原版射线，返回打到的方块和命中点。所以这里把视角
/// 临时扳到"眼睛 → 目标"这条直线上、打一枪、再按命中点比距离 —— 同一次 tick 里
/// 真正的瞄准随后会把它覆盖掉，渲染看不到这一下。
fn ray_clear(host: &mut dyn ClientHost, eye: [f64; 3], target: [f64; 3], saved: Option<(f32, f32)>) -> bool {
    let dx = target[0] - eye[0];
    let dy = target[1] - eye[1];
    let dz = target[2] - eye[2];
    let horiz = (dx * dx + dz * dz).sqrt();
    let dist = (horiz * horiz + dy * dy).sqrt();
    if dist < 0.5 {
        return true;
    }
    let yaw = (-dx).atan2(dz).to_degrees() as f32;
    let pitch = (-dy).atan2(horiz.max(0.001)).to_degrees() as f32;
    let ok = host.set_local_rotation(yaw, pitch).is_ok();
    let clear = if !ok {
        true
    } else {
        match host.raycast((dist + 1.0) as f32) {
            Some(hit) => {
                let hx = hit.x - eye[0];
                let hy = hit.y - eye[1];
                let hz = hit.z - eye[2];
                let hd = (hx * hx + hy * hy + hz * hz).sqrt();
                hd + LOS_MARGIN >= dist
            }
            None => true,
        }
    };
    if let Some((yaw, pitch)) = saved {
        let _ = host.set_local_rotation(yaw, pitch);
    }
    clear
}

fn line_clear(host: &mut dyn ClientHost, eye: [f64; 3], target: &Target) -> bool {
    let saved = read_view(host as &dyn ClientHost);
    // 先打身体中心；小体型生物贴着地面/草时中心那一点容易擦到地形，
    // 再试上胸/头顶附近和偏上一点，任意一点通就算看得见。
    let h = target.hi[1] - target.lo[1];
    let points = [
        target.centre,
        [target.centre[0], target.lo[1] + h * 0.78, target.centre[2]],
        [target.centre[0], target.lo[1] + h * 0.25, target.centre[2]],
    ];
    for p in points {
        if ray_clear(host, eye, p, saved) {
            return true;
        }
    }
    false
}

/// 最近的一只**看得见**的目标：按距离由近到远试视线，被墙挡住就换下一只。
/// 这就是"弓不再瞄墙后那只"的地方。
fn nearest_clear(host: &mut dyn ClientHost, range: f64) -> Option<Target> {
    let eye = eye_of(host as &dyn ClientHost)?;
    let list = within(host as &dyn ClientHost, range);
    for target in list.into_iter().take(LOS_TRIES) {
        if line_clear(host, eye, &target) {
            return Some(target);
        }
    }
    None
}

/// 最近一次自动攻击/解算的结果，只在 `verbose` 打开时显示在左上角那行后面。
fn note(text: impl Into<String>) {
    *lock(&ATK_NOTE) = text.into();
}

static ATK_NOTE: LazyLock<Mutex<String>> = LazyLock::new(|| Mutex::new(String::new()));

fn size_of(id: u32) -> (f32, f32) {
    lock(&SIZES)
        .get(&id)
        .copied()
        .map(|[w, h]| (w, h))
        .unwrap_or((0.6, 1.8))
}

/// 客户端每帧、每个被绘制的实体问一次：染色，并在第一次看见时把这只怪登记进表。
/// 位置不在每帧读 —— 每帧读实体位置太贵，位置统一交给 tick。
pub fn outline(host: &dyn ClientHost, event: &mut EntityOutlineEvent<'_>) {
    let cfg = chest::cfg();
    if !cfg.hostile && !cfg.hbox && !cfg.atk && !cfg.ranged && !cfg.neutral {
        return;
    }
    // 0.9.25：其他玩家也是目标（PVP）。玩家类型不在 HOSTILES 里，单独走这一支。
    let is_player = event.kind == "minecraft:player";
    let hostile_found = classify_hostile(event.kind);
    let neutral_found = if hostile_found.is_none() {
        classify_neutral(event.kind)
    } else {
        None
    };
    if neutral_found.is_some() && !cfg.neutral {
        return;
    }
    let found: Option<(&'static str, &'static str, bool)> = hostile_found
        .map(|(kind, name)| (kind, name, false))
        .or_else(|| neutral_found.map(|(kind, name)| (kind, name, true)));
    if found.is_none() && !is_player {
        return;
    }
    if is_player && (!cfg.pvp || event.entity_id == ME_ID.load(Ordering::Relaxed)) {
        return;
    }
    if cfg.hostile && is_near(event.entity_id) {
        *event.outline = Some(GLOW);
    }
    if !cfg.hbox && !cfg.atk && !cfg.ranged && !cfg.neutral {
        return;
    }
    // 已在表里就只把"还被画着"记一下（幽灵条目判定要用），不做别的。
    {
        let mut tracked = lock(&TRACKED);
        if let Some(entry) = tracked.iter_mut().find(|entry| entry.id == event.entity_id) {
            entry.seen = chest::ticks();
            return;
        }
    }
    let Some(handle) = host.entity(event.entity_id) else {
        return;
    };
    let Some(pos) = handle.position(host) else {
        return;
    };
    match found {
        Some((kind, name, neutral)) => upsert(
            event.entity_id,
            handle,
            pos,
            kind,
            name,
            None,
            neutral,
            chest::ticks(),
        ),
        None => {
            // 名字只在这里读一次（渲染钩子每帧每实体都会进来，不能每帧问宿主）。
            let name = handle.name(host).unwrap_or_default();
            upsert(
                event.entity_id,
                handle,
                pos,
                "player",
                "玩家",
                Some(name),
                false,
                chest::ticks(),
            )
        }
    }
}

/// `id` 在不在"最近 10 只"这张表里。发光和框都只认它，所以屏幕上的高亮
/// 绝不会超过 `MAX_BOXES` 只，也不会出现"发光了但没框"或反过来。
fn is_near(id: u32) -> bool {
    lock(&NEAREST).contains(&id)
}

/// 穿墙细框：两个 tick 样本之间按渲染的 `partial_tick` 插值，和怪画在同一处。
pub fn draw(_host: &dyn ClientHost, event: &mut SubmitCustomGeometryEvent<'_>) {
    let cfg = chest::cfg();
    if !cfg.ranged {
        // 没开远程也要把上一轮的弹道清掉。
        let mut shot = lock(&RANGED);
        if !shot.arc.is_empty() {
            shot.arc.clear();
        }
    }
    let ticks = chest::ticks();
    if ticks == 0 {
        return;
    }
    let camera = event.view.camera;
    let partial = event.view.partial_tick.clamp(0.0, 1.0);
    let mut lines: Vec<WorldLine> = Vec::new();

    if cfg.hostile && cfg.hbox {
        let range = cfg.hrange;
        let width = cfg.width;
        let mut boxes: Vec<(f64, [f64; 3], [f64; 3], u32)> = {
            let tracked = lock(&TRACKED);
            tracked
                .iter()
                .filter_map(|entry| {
                    if ticks.wrapping_sub(entry.fresh) > FRESH || !is_near(entry.id) {
                        return None;
                    }
                    // 碰撞箱插值：上一 tick 的箱子角 → 这一 tick 的箱子角。
                    // 一步跳出 1.5 格就是传送（潜影贝挪窝），这种不插值，直接落在
                    // 新位置 —— 否则会看到框从旧位置一路滑过去，看着像"框留在原地"。
                    let jump = (0..3)
                        .map(|a| {
                            (entry.lo[a] - entry.prev_lo[a])
                                .abs()
                                .max((entry.hi[a] - entry.prev_hi[a]).abs())
                        })
                        .fold(0.0f64, f64::max);
                    let t = if jump > 1.5 { 1.0 } else { f64::from(partial) };
                    let mut lo = [0.0f64; 3];
                    let mut hi = [0.0f64; 3];
                    for a in 0..3 {
                        lo[a] = entry.prev_lo[a] + (entry.lo[a] - entry.prev_lo[a]) * t;
                        hi[a] = entry.prev_hi[a] + (entry.hi[a] - entry.prev_hi[a]) * t;
                    }
                    let c = box_centre(lo, hi);
                    let dx = c[0] - camera[0];
                    let dy = c[1] - camera[1];
                    let dz = c[2] - camera[2];
                    let d2 = dx * dx + dy * dy + dz * dz;
                    if d2 > range * range {
                        return None;
                    }
                    Some((d2, lo, hi, BOX))
                })
                .collect()
        };
        if !boxes.is_empty() {
            boxes.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
            boxes.truncate(MAX_BOXES);
            lines.reserve(boxes.len() * 12);
            for (_, lo, hi, color) in boxes {
                lines.extend_from_slice(&box_lines(lo, hi, color, width));
            }
        }
    }

    // 远程预测弹道 + 落点十字 + 0.9.29 的预判点。
    if cfg.ranged && cfg.rmark {
        let shot = lock(&RANGED);
        if shot.arc.len() >= 2 {
            for pair in shot.arc.windows(2) {
                lines.push(WorldLine::new(
                    pair[0],
                    pair[1],
                    ARC,
                    1.2,
                    WorldDepth::Tested,
                ));
            }
            // 预判点：箭到达时目标该在的位置（菱形，穿墙画，免得被目标身体挡住）。
            if shot.lead > 0.3 {
                let a = shot.aim;
                let r = 0.3;
                let pts = [
                    [a[0] - r, a[1], a[2]],
                    [a[0], a[1] + r, a[2]],
                    [a[0] + r, a[1], a[2]],
                    [a[0], a[1] - r, a[2]],
                ];
                for i in 0..4 {
                    lines.push(WorldLine::new(
                        pts[i],
                        pts[(i + 1) % 4],
                        LEAD,
                        1.4,
                        WorldDepth::ThroughWalls,
                    ));
                }
            }
            let c = shot.impact;
            let r = 0.22;
            lines.push(WorldLine::new(
                [c[0] - r, c[1], c[2]],
                [c[0] + r, c[1], c[2]],
                ARC,
                1.6,
                WorldDepth::Tested,
            ));
            lines.push(WorldLine::new(
                [c[0], c[1] - r, c[2]],
                [c[0], c[1] + r, c[2]],
                ARC,
                1.6,
                WorldDepth::Tested,
            ));
            lines.push(WorldLine::new(
                [c[0], c[1], c[2] - r],
                [c[0], c[1], c[2] + r],
                ARC,
                1.6,
                WorldDepth::Tested,
            ));
        }
    }

    if !lines.is_empty() {
        event.draw.lines(&lines).ok();
    }
}

/// 按一对箱子角画 12 条边（向外扩 `INFLATE`，免得和皮肤面重合闪烁）。
fn box_lines(lo: [f64; 3], hi: [f64; 3], color: u32, width: f32) -> [WorldLine; 12] {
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

/// 左上角：接在玩家名单下面一行「敌对 N · 最近 名字 Xm」。
pub fn hud(_host: &dyn ClientHost, event: &mut GuiRenderPostEvent<'_>) {
    let cfg = chest::cfg();
    if !cfg.hostile || event.gui_hidden {
        return;
    }
    let ticks = chest::ticks();
    if ticks == 0 {
        return;
    }
    let size = event.batch.size();
    if size[0] < 60.0 || size[1] < 40.0 {
        return;
    }
    let Some(camera) = _host.camera() else {
        return;
    };
    let cam = camera.position;
    let range = cfg.hrange;
    let range2 = range * range;
    let mut list: Vec<(f64, &'static str, String)> = {
        let tracked = lock(&TRACKED);
        tracked
            .iter()
            .filter_map(|entry| {
                if ticks.wrapping_sub(entry.fresh) > FRESH {
                    return None;
                }
                if entry.pname.is_some() && !cfg.pvp {
                    return None;
                }
                if entry.neutral && !cfg.neutral {
                    return None;
                }
                let c = box_centre(entry.lo, entry.hi);
                let dx = c[0] - cam[0];
                let dy = c[1] - cam[1];
                let dz = c[2] - cam[2];
                let d2 = dx * dx + dy * dy + dz * dz;
                (d2 <= range2).then(|| (d2, entry.kind, label(entry.name, &entry.pname)))
            })
            .collect()
    };
    if list.is_empty() {
        return;
    }
    list.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    // 和框/发光同一个口径：最多 10 只。
    list.truncate(MAX_BOXES);
    let d2 = list[0].0;
    let name = list[0].2.clone();
    let mut label = format!("敌对 {} · 最近 {name} {:.0}m", list.len(), d2.sqrt());
    if cfg.verbose {
        let shot = lock(&RANGED).note.clone();
        if !shot.is_empty() {
            label.push_str(" · ");
            label.push_str(&shot);
        } else {
            let last = lock(&ATK_NOTE).clone();
            if !last.is_empty() {
                label.push_str(" · ");
                label.push_str(&last);
            }
        }
    }
    let x = 4.0f32;
    let y = crate::players::hud_bottom().max(4.0) + 2.0;
    event.batch.text(&label, [x, y], COLOR_HUD, true);
    crate::players::set_hud_bottom(y + 10.0);
}

/// `client_attack_target`：只接管我们自己点的那一下，把准星外的怪补进目标列表。
/// 目标列表非空之后，原版就不会再拿这一下左键去挖方块。
pub fn attack_target(host: &mut dyn ClientHost, event: &mut ClientAttackTargetEvent<'_>) -> Flow {
    if !OUR_CLICK.swap(false, Ordering::Relaxed) {
        return Flow::Continue;
    }
    // 这一下左键已经开始处理，临时强制选中的目标用完即还原。
    if let Some((saved, _)) = lock(&SAVED_TARGETING).take() {
        host.set_targeting(saved);
        // 还原到默认准星后，强制目标仍在列表里（targeting 在选目标时已经把
        // 我们指定的实体算成 crosshair_target）；万一宿主没带进来，再兜底补最近的。
    }
    if event.targets.is_empty() {
        let cfg = chest::cfg();
        let host_ref: &dyn ClientHost = &*host;
        if let Some(found) = nearest(host_ref, cfg.atkrange) {
            event.targets.push(found.handle);
        } else {
            return Flow::Cancel;
        }
    }
    Flow::Continue
}
