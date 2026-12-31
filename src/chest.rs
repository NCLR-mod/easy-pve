//! 箱子描边：身边的容器画一圈细线，穿墙可见。范围、线宽、读取速度都在
//! Options > Mods > easy_pve 页里调（`register_setting`，值由游戏保存）。
//!
//! 客户端读得到方块状态（`level.block`），所以不用走 ask/reply。为了不让
//! 大半径把 iPad 拖住，扫描是**分片**的：一张按到玩家距离排好序的偏移表，
//! 每 tick 只读 `speed` 个格子，光标往前挪，一圈扫完再从头开始；每扫完一圈
//! 才把这一轮没再见到的条目丢掉。玩家挪远了就重置光标，先扫脚边。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex};

use mod_api::{
    BlockKey, ClientHost, Registrar, SettingSpec, SubmitCustomGeometryEvent, Text, WorldDepth,
    WorldLine,
};

/// 扫描半径（格，水平）的上下限与默认值，和设置页那条滑条同一套数。
pub(crate) const REACH_MIN: i32 = 8;
pub(crate) const REACH_MAX: i32 = 64;
const REACH_DEFAULT: i32 = 32;
/// 一圈最多取上下各多少层。
const LAYERS: i32 = 6;
/// 每 tick 读取量的上下限与默认值。
/// 0.9.4：默认从 800 降到 240、下限放到 64 —— 每一次 `level.block` 都是一次
/// 跨 wasm 边界的宿主调用，慢机器上一次几十微秒，800 次/刻就顶到引擎给钩子
/// 的 100 ms 预算上限，整组会被判"超时"直接停掉（见 latest.log 的
/// `stopped its group: Hook ... epoch deadline`）。
pub(crate) const SPEED_MIN: f64 = 32.0;
pub(crate) const SPEED_MAX: f64 = 1920.0;
/// 0.11.6：默认 240 -> 96。手机上每次跨 wasm 边界的 level.block 要几百微秒，
/// 240 次很容易把一次 client_tick_post 顶过引擎的 100 ms 预算；扫描是一圈一圈循环的，
/// 慢一点只是晚几百毫秒扫完，不影响框的显示。
const SPEED_DEFAULT: f64 = 96.0;
/// 0.11.6：一次 client_tick_post 里扫描最多占用的毫秒数（按宿主时钟算）。
/// 到点就收手，把剩下的格子留给下一 tick，保证排在扫描后面的玩家/敌对/群系更新
/// 每次都能执行到 —— 以前一超时整次钩子被引擎打断，那些更新就全被跳过了。
const SLICE_MS: u64 = 6;
/// 描边显示距离的上下限与默认值（格）。
pub(crate) const DRAW_MIN: f64 = 8.0;
pub(crate) const DRAW_MAX: f64 = 96.0;
const DRAW_DEFAULT: f64 = 64.0;
/// 线宽上下限与默认值（屏幕像素）。
pub(crate) const WIDTH_MIN: f64 = 1.0;
pub(crate) const WIDTH_MAX: f64 = 4.0;
const WIDTH_DEFAULT: f64 = 1.6;
/// 一帧最多描几个框（12 条线一个，容量 4096 条）：箱子和矿石各算各的。
const MAX_BOXES: usize = 120;
/// 0.10.2：矿石框上限的上下限与默认值。框太密时彼此重叠成一片，看不出是
/// 哪一格，默认只画最近的 40 个。
pub(crate) const ORE_MAX_MIN: usize = 8;
pub(crate) const ORE_MAX_MAX: usize = 120;
const ORE_MAX_DEFAULT: usize = 40;
/// 0.10.2：一轮扫描里"读到矿石 / 读到方块"的比例超过这个值，就认定服务端
/// 在做反矿透。真实世界 32 格半径一圈读下来，矿石一般只占 1%~2%；反矿透会
/// 把大片石头换成矿（mode 2），比例动辄三成以上。
const XRAY_RATIO: f64 = 0.25;
/// 判定至少要这么多读数，免得刚进世界只读了几十格就误判。
const XRAY_MIN_READS: u32 = 1500;
/// 出框一点点，免得和方块自己的面打架。
const INFLATE: f64 = 0.004;

/// 一种目标方块：方块键 + 描边颜色（0xAARRGGBB）+ 是不是矿石。
#[derive(Clone, Copy)]
struct Kind {
    key: BlockKey,
    color: u32,
    ore: bool,
    /// 0.12.0：地狱门（下界传送门方块）。
    portal: bool,
}

/// 记下来的一个目标（箱子或矿石）。0.9.4 起坐标就是 map 的键，
/// 不再每命中一个就线性找一遍（老的 `iter_mut().find` 在矿石多的时候
/// 是 O(命中数 × 已记录数)，同样会拖爆钩子预算）。
#[derive(Clone, Copy)]
struct Found {
    color: u32,
    cycle: u32,
    ore: bool,
    /// 0.12.0：地狱门。
    portal: bool,
}

/// 0.9.1：容器统一白框；矿石各自用矿产物的颜色。
const CONTAINER: u32 = 0xFFFF_3FD2u32; // 0.9.5 容器：品红（矿石里没有粉色，和白/灰/蓝都不撞）
/// 0.9.17：潜影盒单独一色（荧光黄绿）。基地里箱子和潜影盒原先都是品红，
/// 找那一只的时候分不出哪个是潜影盒；黄绿和品红、和九种矿石色都错得最开。
const SHULKER: u32 = 0xFFA8_FF3Cu32;
const COAL: u32 = 0xFF4A_4A4Au32; // 煤：近黑灰（纯黑在洞里看不见）
const IRON: u32 = 0xFF8F_A8C4u32; // 0.9.5 铁：偏冷的钢蓝灰（原米白和石英、白框糊成一片）
const COPPER: u32 = 0xFFDE_7B4Fu32; // 铜：粗铜橙
const GOLD: u32 = 0xFFFF_D24Au32; // 金：金黄
const REDSTONE: u32 = 0xFFE8_2020u32; // 红石：红
const LAPIS: u32 = 0xFF30_50D8u32; // 青金石：深蓝
const DIAMOND: u32 = 0xFF4A_E0FFu32; // 钻石：亮青
const EMERALD: u32 = 0xFF3B_E07Au32; // 绿宝石：绿
const QUARTZ: u32 = 0xFFF0_F0F0u32; // 下界石英：近白
const DEBRIS: u32 = 0xFF9A_6A50u32; // 远古残骸：褐色（下界岩里的那种）
/// 0.12.0：地狱门（下界传送门方块）颜色 —— 亮紫，和品红容器、荧光黄绿潜影盒都错得开。
const PORTAL: u32 = 0xF0C0_60FFu32;
/// 0.12.0：一帧最多画多少个地狱门方块框（一个 2×3 的门是 6 格）。
/// 0.12.2：24 → 48，两个标准门加十字门也画得全。
const MAX_PORTALS: usize = 48;

/// 进世界后已经过的客户端 tick 数（0 = 不在世界里）。
static TICKS: AtomicU32 = AtomicU32::new(0);
/// 进世界前这么多 tick 只更新设置、不扫方块：世界刚加载那一两秒宿主最忙。
const WARMUP_TICKS: u32 = 40;

/// 0.9.13：周期性"自检"整段删掉 —— 那一行在多人服、多 mod 同装时既挤屏又吵，
/// 用户明确不要"隔一段时间提示一次"。报名（已启用横幅）也一起删了。
/// 自上次进世界以来读过（拿到状态）的方块数。
static READS: AtomicU32 = AtomicU32::new(0);
/// 读过并命中名单（且对应开关是开的）的方块数。
static HITS: AtomicU32 = AtomicU32::new(0);
/// 取玩家 / 取世界 / 取坐标 失败过多少次——说明是在服务端没给数据的那种场景。
static FAIL_PLAYER: AtomicU32 = AtomicU32::new(0);
static FAIL_LEVEL: AtomicU32 = AtomicU32::new(0);
static FAIL_POS: AtomicU32 = AtomicU32::new(0);
/// 渲染钩子最近一帧：视野内命中几个、最终提交多少条线（0 = 钩子没被调用或全被丢了）。
static NEAR: AtomicU32 = AtomicU32::new(0);
static LINES: AtomicU32 = AtomicU32::new(0);

/// 0.10.2：这一圈累计读到的方块数、其中矿石的个数，扫完一圈算比例再归零。
static CYCLE_READS: AtomicU32 = AtomicU32::new(0);
static CYCLE_ORES: AtomicU32 = AtomicU32::new(0);
/// 判定结果：客户端手里的矿石绝大部分是服务端刷出来的假矿。
static OBFUSCATED: AtomicBool = AtomicBool::new(false);
/// 提示每个世界只说一次（离开世界时清掉）。
static WARNED: AtomicBool = AtomicBool::new(false);

/// 0.3.0：`submit_custom_geometry` / `render_fog` 这些渲染钩子里**一律不调宿主**，
/// 所以设置值在 tick 里读一份存这儿，渲染钩子只读缓存。
#[derive(Clone, Copy)]
pub(crate) struct Cfg {
    pub(crate) outline: bool,
    /// 0.9.17：只画潜影盒（找盒子时普通箱子/木桶/末影箱全滤掉）。
    pub(crate) shulkers_only: bool,
    pub(crate) ores: bool,
    /// 0.10.2：判定服务端在做反矿透（视野里矿石比例远超真实世界）时，
    /// 自动停画矿石框 —— 那些是服务端随机刷的假矿，框了也只是噪声。
    pub(crate) xray_off: bool,
    /// 0.10.2：一帧最多画多少个矿石框（箱子仍用 MAX_BOXES）。
    pub(crate) oremax: usize,
    /// 0.4.0：玩家雷达。
    pub(crate) players: bool,
    pub(crate) prange: f64,
    /// 0.9.18：敌对生物红色高亮、穿墙框、高亮距离、自动攻击、攻击距离。
    pub(crate) hostile: bool,
    pub(crate) hbox: bool,
    pub(crate) hrange: f64,
    pub(crate) atk: bool,
    pub(crate) atkrange: f64,
    /// 0.9.20：出手前扳视线。
    pub(crate) aim: bool,
    /// 0.11.5：瞄准时真的把视野转过去（关 = 只在本 tick 内静默对准，视角不动）。
    pub(crate) aimview: bool,
    /// 0.9.21：远程辅助瞄准、辅助距离、预测弹道。
    pub(crate) ranged: bool,
    pub(crate) rrange: f64,
    pub(crate) rmark: bool,
    /// 0.9.23：视角平滑（每 tick 最大转角）、近战跳劈暴击。
    pub(crate) smooth: bool,
    pub(crate) turn: f64,
    pub(crate) crit: bool,
    /// 0.12.7：把中立/被动生物也纳入锁定（自动攻击 / 远程瞄准 / 红框高亮）。
    pub(crate) neutral: bool,
    /// 0.12.7：落地水、自动装水（服务端半使用）。
    pub(crate) mlg: bool,
    pub(crate) mlgmin: f64,
    /// 0.9.25：多人 PVP —— 把其他玩家也当成敌对目标（红框/自动攻击/跳劈/远程全接管）。
    pub(crate) pvp: bool,
    /// 0.12.0：地狱门高亮（穿墙紫框）、玩家坐标列表、主世界/下界坐标换算。
    pub(crate) portals: bool,
    pub(crate) coords: bool,
    pub(crate) conv: bool,
    /// 0.12.4：坐标列表里除自己外最多列几个在线玩家。
    pub(crate) coordmax: usize,
    /// 0.4.1：自检（把自己也当作"别人"框出来）与雷达诊断（聊天栏报数）。
    pub(crate) selftest: bool,
    pub(crate) verbose: bool,
    /// 0.14.2：掉落物名称显示（无背景白字、靠近才显示）与高亮穿墙（原版发光描边）。
    pub(crate) dropnames: bool,
    pub(crate) dropdist: f64,
    pub(crate) drophl: bool,
    pub(crate) reach: i32,
    pub(crate) budget: usize,
    pub(crate) draw: f64,
    pub(crate) width: f32,
}

static CFG: Mutex<Cfg> = Mutex::new(Cfg {
    outline: false,
    shulkers_only: false,
    ores: false,
    xray_off: false,
    oremax: ORE_MAX_DEFAULT,
    players: false,
    prange: 128.0,
    hostile: false,
    hbox: false,
    hrange: 50.0,
    atk: false,
    atkrange: 3.0,
    aim: false,
    // 0.11.5：默认不真的转视野 —— 只在出手那一 tick 里静默对准，玩家看着一点不动。
    aimview: false,
    ranged: false,
    rrange: 32.0,
    rmark: false,
    smooth: false,
    turn: 25.0,
    crit: false,
    neutral: false,
    mlg: false,
    mlgmin: crate::qol::MLG_MIN_DEFAULT,
    pvp: false,
    portals: false,
    coords: false,
    conv: false,
    coordmax: 7,
    selftest: false,
    verbose: false,
    dropnames: false,
    dropdist: crate::drops::DROP_DIST_DEFAULT,
    drophl: false,
    reach: REACH_DEFAULT,
    budget: SPEED_DEFAULT as usize,
    draw: DRAW_DEFAULT,
    width: WIDTH_DEFAULT as f32,
});

pub(crate) fn cfg() -> Cfg {
    *lock(&CFG)
}

/// 进世界后的客户端 tick 数（0 = 不在世界里）。别的模块也用它当时间基准。
pub(crate) fn ticks() -> u32 {
    TICKS.load(Ordering::Relaxed)
}

pub(crate) fn refresh(host: &mut dyn ClientHost) {
    let mut c = lock(&CFG);
    c.outline = host.setting_bool("outline").unwrap_or(false);
    c.shulkers_only = host.setting_bool("shulkers_only").unwrap_or(false);
    c.ores = host.setting_bool("ores").unwrap_or(false);
    c.xray_off = host.setting_bool("xray_off").unwrap_or(false);
    c.oremax = host
        .setting_f64("oremax")
        .unwrap_or(ORE_MAX_DEFAULT as f64)
        .round()
        .clamp(ORE_MAX_MIN as f64, ORE_MAX_MAX as f64) as usize;
    c.players = host.setting_bool("players").unwrap_or(false);
    c.dropnames = host.setting_bool("dropnames").unwrap_or(false);
    c.drophl = host.setting_bool("drophl").unwrap_or(false);
    c.dropdist = host
        .setting_f64("dropdist")
        .unwrap_or(crate::drops::DROP_DIST_DEFAULT)
        .clamp(crate::drops::DROP_DIST_MIN, crate::drops::DROP_DIST_MAX);
    c.portals = host.setting_bool("portals").unwrap_or(false);
    c.coords = host.setting_bool("coords").unwrap_or(false);
    c.conv = host.setting_bool("coordconv").unwrap_or(false);
    c.coordmax = host
        .setting_f64("coordmax")
        .unwrap_or(7.0)
        .round()
        .clamp(crate::coords::COORDMAX_MIN, crate::coords::COORDMAX_MAX) as usize;
    c.selftest = host.setting_bool("selftest").unwrap_or(false);
    c.verbose = host.setting_bool("verbose").unwrap_or(false);
    c.prange = host
        .setting_f64("prange")
        .unwrap_or(128.0)
        .clamp(16.0, 256.0);
    c.hostile = host.setting_bool("hostile").unwrap_or(false);
    c.hbox = host.setting_bool("hbox").unwrap_or(false);
    c.hrange = host
        .setting_f64("hrange")
        .unwrap_or(50.0)
        .clamp(16.0, 50.0);
    c.atk = host.setting_bool("atk").unwrap_or(false);
    c.atkrange = host
        .setting_f64("atkrange")
        .unwrap_or(3.0)
        .clamp(2.0, 4.5);
    c.aim = host.setting_bool("aim").unwrap_or(false);
    c.aimview = host.setting_bool("aimview").unwrap_or(false);
    c.ranged = host.setting_bool("ranged").unwrap_or(false);
    c.rrange = host
        .setting_f64("rrange")
        .unwrap_or(32.0)
        .clamp(8.0, 64.0);
    c.rmark = host.setting_bool("rmark").unwrap_or(false);
    c.smooth = host.setting_bool("smooth").unwrap_or(false);
    c.turn = host
        .setting_f64("turn")
        .unwrap_or(25.0)
        .clamp(5.0, 60.0);
    c.crit = host.setting_bool("crit").unwrap_or(false);
    c.neutral = host.setting_bool("neutral").unwrap_or(false);
    c.mlg = host.setting_bool("mlg").unwrap_or(false);
    c.mlgmin = host
        .setting_f64("mlgmin")
        .unwrap_or(crate::qol::MLG_MIN_DEFAULT)
        .clamp(crate::qol::MLG_MIN_MIN, crate::qol::MLG_MIN_MAX);
    c.pvp = host.setting_bool("pvp").unwrap_or(false);
    c.reach = host
        .setting_f64("reach")
        .unwrap_or(REACH_DEFAULT as f64)
        .round()
        .clamp(REACH_MIN as f64, REACH_MAX as f64) as i32;
    c.budget = host
        .setting_f64("speed")
        .unwrap_or(SPEED_DEFAULT)
        .round()
        .clamp(SPEED_MIN, SPEED_MAX) as usize;
    c.draw = host
        .setting_f64("draw")
        .unwrap_or(DRAW_DEFAULT)
        .clamp(DRAW_MIN, DRAW_MAX);
    c.width = host
        .setting_f64("width")
        .unwrap_or(WIDTH_DEFAULT)
        .clamp(WIDTH_MIN, WIDTH_MAX) as f32;
}

static KINDS: LazyLock<Mutex<Vec<Kind>>> = LazyLock::new(|| Mutex::new(Vec::new()));
static FOUND: LazyLock<Mutex<HashMap<[i32; 3], Found>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
/// 当前半径对应的偏移表；半径变了才重建。
static OFFSETS: LazyLock<Mutex<(i32, Vec<[i32; 3]>)>> = LazyLock::new(|| Mutex::new((0, Vec::new())));
static CURSOR: AtomicUsize = AtomicUsize::new(0);
static CYCLE: AtomicU32 = AtomicU32::new(0);
static BASE: LazyLock<Mutex<[i32; 3]>> = LazyLock::new(|| Mutex::new([0, 0, 0]));

fn lock<T>(mutex: &'static Mutex<T>) -> std::sync::MutexGuard<'static, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 一张按水平距离从近到远排好的偏移表：近的先扫。
///
/// 0.9.4：改成**按方环一圈圈生成**（r = 0, 1, 2 …），不再建完 5 万条再
/// `sort_by_key` 排序。老的写法第一次扫描要先排 54925 个元素，慢机器上
/// 光这一下就可能吃掉几十毫秒，正好撞上钩子 100 ms 的预算；现在只做一次
/// 线性 push，没有排序、没有比较函数。
fn build_offsets(reach: i32) -> Vec<[i32; 3]> {
    let side = (2 * reach + 1) as usize;
    let mut list = Vec::with_capacity(side * side * (2 * LAYERS as usize + 1));
    // r = 0：只有自己脚下这一柱。
    for y in -LAYERS..=LAYERS {
        list.push([0, y, 0]);
    }
    for r in 1..=reach {
        // 一条环上的格子：(x, z) 满足 max(|x|, |z|) == r。
        let ring = |x: i32, z: i32, list: &mut Vec<[i32; 3]>| {
            for y in -LAYERS..=LAYERS {
                list.push([x, y, z]);
            }
        };
        for x in -r..=r {
            ring(x, -r, &mut list);
            ring(x, r, &mut list);
        }
        for z in (-r + 1)..r {
            ring(-r, z, &mut list);
            ring(r, z, &mut list);
        }
    }
    list
}

/// 当前半径的表；半径变了就重建（只在拖滑条那一 tick 发生一次）。
fn offsets(reach: i32) -> std::sync::MutexGuard<'static, (i32, Vec<[i32; 3]>)> {
    let mut cached = lock(&OFFSETS);
    if cached.0 != reach || cached.1.is_empty() {
        cached.1 = build_offsets(reach);
        cached.0 = reach;
        CURSOR.store(0, Ordering::Relaxed);
    }
    cached
}

pub fn register(r: &mut dyn Registrar) {
    {
        let mut kinds = lock(&KINDS);
        kinds.clear();
        // 0.9.1：所有容器统一边框（不再按方块种类分色）。
        // 0.9.5：从白色改成品红 —— 白框和铁、石英的浅色边框分不清。
        for id in [
            "minecraft:chest",
            "minecraft:trapped_chest",
            "minecraft:barrel",
            "minecraft:ender_chest",
            "minecraft:copper_chest",
            "minecraft:exposed_copper_chest",
            "minecraft:weathered_copper_chest",
            "minecraft:oxidized_copper_chest",
        ] {
            kinds.push(Kind {
                key: r.block_key(id),
                color: CONTAINER,
                ore: false,
                portal: false,
            });
        }
        // 0.9.17：潜影盒单独认一遍，换成荧光黄绿；下面是全部 17 种。
        for id in [
            "minecraft:shulker_box",
            "minecraft:white_shulker_box",
            "minecraft:orange_shulker_box",
            "minecraft:magenta_shulker_box",
            "minecraft:light_blue_shulker_box",
            "minecraft:yellow_shulker_box",
            "minecraft:lime_shulker_box",
            "minecraft:pink_shulker_box",
            "minecraft:gray_shulker_box",
            "minecraft:light_gray_shulker_box",
            "minecraft:cyan_shulker_box",
            "minecraft:purple_shulker_box",
            "minecraft:blue_shulker_box",
            "minecraft:brown_shulker_box",
            "minecraft:green_shulker_box",
            "minecraft:red_shulker_box",
            "minecraft:black_shulker_box",
        ] {
            kinds.push(Kind {
                key: r.block_key(id),
                color: SHULKER,
                ore: false,
                portal: false,
            });
        }
        // 矿石：资源包画不出"六面全被埋"的矿石（mesher 按方块状态的 solid 属性
        // 跳过四周全是实心方块的那一格），只能在客户端自己画框。
        // 0.9.1：全部矿石都认，边框用这块矿石自己的颜色（以前只有 6 种，
        // 青金石/红石/煤/铁/铜根本不在名单里，所以它们从来没框）。
        // 0.9.2：这里只能写**真实存在的方块 id**。lit_redstone_ore 不是方块，
        // 红石矿踩亮只是同一个方块的一个 blockstate，写错会在注册阶段被
        // 拒绝（refused），加载直接卡住 —— 已删。
        for (id, color) in [
            ("minecraft:coal_ore", COAL),
            ("minecraft:deepslate_coal_ore", COAL),
            ("minecraft:iron_ore", IRON),
            ("minecraft:deepslate_iron_ore", IRON),
            ("minecraft:copper_ore", COPPER),
            ("minecraft:deepslate_copper_ore", COPPER),
            ("minecraft:gold_ore", GOLD),
            ("minecraft:deepslate_gold_ore", GOLD),
            ("minecraft:nether_gold_ore", GOLD),
            ("minecraft:redstone_ore", REDSTONE),
            ("minecraft:deepslate_redstone_ore", REDSTONE),
            ("minecraft:lapis_ore", LAPIS),
            ("minecraft:deepslate_lapis_ore", LAPIS),
            ("minecraft:diamond_ore", DIAMOND),
            ("minecraft:deepslate_diamond_ore", DIAMOND),
            ("minecraft:emerald_ore", EMERALD),
            ("minecraft:deepslate_emerald_ore", EMERALD),
            ("minecraft:nether_quartz_ore", QUARTZ),
            ("minecraft:ancient_debris", DEBRIS),
        ] {
            kinds.push(Kind {
                key: r.block_key(id),
                color,
                ore: true,
                portal: false,
            });
        }
        // 0.12.0：地狱门（下界传送门方块）。只给这一种方块画紫框。
        // 0.12.3：放回共享扫描（和箱子/矿石同一次读取，不额外花时间）；
        // 不再用 add_section_geometry 逐段读方块 —— 那会在网格化线程里
        // 每段多打几百次 wasm↔宿主调用，实测把游戏拖得很卡。
        kinds.push(Kind {
            key: r.block_key("minecraft:nether_portal"),
            color: PORTAL,
            ore: false,
            portal: true,
        });
    }

    // 设置页（Options > Mods > easy_pve）：值不是默认值时游戏把它记在该 mod 的数据目录里。
    let _ = r.register_setting(
        SettingSpec::toggle("outline", "箱子描边", false)
            .tooltip("关掉就什么都不画，扫描也一起停。"),
    );
    let _ = r.register_setting(
        SettingSpec::toggle("shulkers_only", "只画潜影盒", false).tooltip(
            "开：只画潜影盒的黄绿框，普通箱子/木桶/末影箱全部不画，找盒子时清屏。",
        ),
    );
    let _ = r.register_setting(
        SettingSpec::toggle("ores", "矿石高亮（穿墙）", false).tooltip(
            "煤/铁/铜/金/红石/青金石/钻石/绿宝石/石英/远古残骸全部画穿墙框（19 个方块 id），颜色跟矿石本身一致；六面全被埋的矿石资源包画不出来，只能靠它。",
        ),
    );
    let _ = r.register_setting(
        SettingSpec::range(
            "oremax",
            "矿石框上限（个）",
            ORE_MAX_MIN as f64,
            ORE_MAX_MAX as f64,
            8.0,
            ORE_MAX_DEFAULT as f64,
        )
        .tooltip("一帧最多画几个矿石框，只画离你最近的那些；框太多会糊成一片。"),
    );
    let _ = r.register_setting(
        SettingSpec::toggle("xray_off", "反矿透时停用矿石框", false).tooltip(
            "一圈扫下来矿石占比超过 25%（真实世界约 1%，反矿透会刷满假矿）就自动停画矿石框，并提示一次。",
        ),
    );
    let _ = r.register_setting(
        SettingSpec::toggle("portals", "地狱门高亮（穿墙）", false).tooltip(
            "主世界/下界里的地狱门（下界传送门方块）画一圈亮紫穿墙框，和箱子/矿石共用同一次慢速扫描（不额外花时间）。找得快慢取决于下面的「扫描速度」，能扫多远取决于「扫描半径」。",
        ),
    );
    let _ = r.register_setting(
        SettingSpec::range(
            "reach",
            "扫描半径（格）",
            REACH_MIN as f64,
            REACH_MAX as f64,
            4.0,
            REACH_DEFAULT as f64,
        )
        .tooltip("水平半径，上下各 6 层。越大扫一圈越久。"),
    );
    let _ = r.register_setting(
        SettingSpec::range(
            "draw",
            "描边显示距离（格）",
            DRAW_MIN,
            DRAW_MAX,
            8.0,
            DRAW_DEFAULT,
        )
        .tooltip("多远以内的箱子才画线；比扫描半径大才有意义。"),
    );
    let _ = r.register_setting(
        SettingSpec::range("width", "线宽（像素）", WIDTH_MIN, WIDTH_MAX, 0.2, WIDTH_DEFAULT)
            .tooltip("1 最细，4 最粗。"),
    );
    let _ = r.register_setting(
        SettingSpec::range(
            "speed",
            "每刻读取方块数",
            SPEED_MIN,
            SPEED_MAX,
            160.0,
            SPEED_DEFAULT,
        )
        .tooltip("越大扫得越快、越吃 CPU；半径 32 一圈约 5.5 万格。"),
    );
}

/// 一个类别的"最近 N 个"，容量固定，按 (距离², 坐标) 从小到大排。
///
/// 0.10.2：老写法从 `HashMap` 里按哈希顺序取前 512 个候选，**再**按距离排
/// 这 512 个、各取 120 个。哈希顺序跟坐标无关，插入/扩容一变就整批换人；
/// 而且矿石一多（反矿透的服务端尤其多）这 512 个只是随机抽样，里面可能
/// 一个近的都没有。表现出来就是走路时满屏矿石框随机跳动。
/// 现在改成确定性的"最近 N 个"：同一世界状态永远选出同一批框，只会随着
/// 走动平滑地增删，不再整批洗牌。
struct Nearest {
    max: usize,
    /// (距离² 的定点值, 坐标, 颜色)，升序；坐标只用来给同距离做次序。
    items: Vec<(u64, [i32; 3], u32)>,
}

impl Nearest {
    fn new(max: usize) -> Self {
        Self {
            max,
            items: Vec::with_capacity(max.min(128)),
        }
    }

    fn len(&self) -> usize {
        self.items.len()
    }

    fn push(&mut self, distance: f64, pos: [i32; 3], color: u32) {
        if self.max == 0 {
            return;
        }
        // 1/1024 格² 的定点：既保序，又不用浮点比较定次序。
        let key = (distance * 1024.0) as u64;
        if self.items.len() >= self.max {
            if let Some(last) = self.items.last() {
                if key > last.0 || (key == last.0 && pos >= last.1) {
                    return;
                }
            }
        }
        let at = self
            .items
            .partition_point(|it| it.0 < key || (it.0 == key && it.1 < pos));
        self.items.insert(at, (key, pos, color));
        if self.items.len() > self.max {
            self.items.pop();
        }
    }
}
/// 复用的画线缓冲：原来每帧都新建一个 1400 多条线的 Vec。
static LINES_BUF: LazyLock<Mutex<Vec<WorldLine>>> = LazyLock::new(|| Mutex::new(Vec::new()));

/// 0.9.15：扫描结果变一次就 +1。渲染钩子拿它当"这张表还是不是上一帧那张"。
static REV: AtomicU32 = AtomicU32::new(0);

/// 0.9.15：上一帧画出来的那批线对应什么条件。相机没动、扫描表没变、
/// 设置没改，就直接把上一帧的缓冲再交一次，不再遍历/排序/重建几千条线。
#[derive(Clone, Copy, PartialEq, Eq)]
struct DrawKey {
    /// 相机位置，按 0.02 格量化（走路时每帧都会变，站着不动就不变）。
    cam: [i64; 3],
    rev: u32,
    /// 0.10.2：这里存的是"这一帧到底画不画矿石框"——已经被反矿透判定关掉
    /// 时它是 false，判定翻转会自己触发一次重建。
    ores: bool,
    ores_max: i64,
    portals: bool,
    outline: bool,
    shulkers: bool,
    draw: i64,
    width: i64,
}

static DRAW_KEY: LazyLock<Mutex<Option<DrawKey>>> = LazyLock::new(|| Mutex::new(None));

/// 上一次真正重建几何的时刻（毫秒）。只用来给"新扫到一个框"这种变化做节流。
static LAST_BUILD: AtomicU64 = AtomicU64::new(0);
/// 因"表里多了新框"而重建的最小间隔：最多 4 次/秒。
const REBUILD_MS: u64 = 250;

fn quant(v: f64, step: f64) -> i64 {
    (v / step).round() as i64
}

/// 离开世界/换世界：把所有跟世界绑定的缓存清零。
fn reset_world() {
    TICKS.store(0, Ordering::Relaxed);
    lock(&FOUND).clear();
    *lock(&DRAW_KEY) = None;
    lock(&LINES_BUF).clear();
    REV.fetch_add(1, Ordering::Relaxed);
    CURSOR.store(0, Ordering::Relaxed);
    READS.store(0, Ordering::Relaxed);
    HITS.store(0, Ordering::Relaxed);
    FAIL_PLAYER.store(0, Ordering::Relaxed);
    FAIL_LEVEL.store(0, Ordering::Relaxed);
    FAIL_POS.store(0, Ordering::Relaxed);
    NEAR.store(0, Ordering::Relaxed);
    LINES.store(0, Ordering::Relaxed);
    CYCLE_READS.store(0, Ordering::Relaxed);
    CYCLE_ORES.store(0, Ordering::Relaxed);
    OBFUSCATED.store(false, Ordering::Relaxed);
    WARNED.store(false, Ordering::Relaxed);
}

/// 客户端每 tick 走一小片：把光标往前推 `speed` 个格子。
/// 0.3.0：进世界先空转 40 tick（只同步设置），之后才开始读方块。
pub fn scan(host: &mut dyn ClientHost) {
    // 0.11.6：不再拿 host.playing() 当"在不在世界里"的门。打开背包/箱子/暂停、
    // 或者宿主版本里 playing() 在触屏 HUD 下返回 false 时，原来会把整个描边、
    // 雷达、敌对标记全部清掉 —— 表现就是这些功能一下全没了。改成只要本地玩家
    // 还在世界里（local_player 有值）就工作，离开世界时 local_player 变 None 再清零。
    let Some(player) = host.local_player() else {
        reset_world();
        return;
    };
    let ticks = TICKS.fetch_add(1, Ordering::Relaxed) + 1;
    if ticks == 1 || ticks % 20 == 0 {
        refresh(host);
    }
    let cfg = cfg();

    if (!cfg.outline && !cfg.ores && !cfg.shulkers_only && !cfg.portals) || ticks < WARMUP_TICKS {
        return;
    }
    let Some(level) = player.level(host) else {
        FAIL_LEVEL.fetch_add(1, Ordering::Relaxed);
        return;
    };
    let Some(at) = player.entity().position(host) else {
        FAIL_POS.fetch_add(1, Ordering::Relaxed);
        return;
    };
    let base = [at[0] as i32, at[1] as i32, at[2] as i32];

    // 玩家挪远了：从头开始，先看脚边。
    let moved = {
        let last = *lock(&BASE);
        (last[0] - base[0]).abs() + (last[2] - base[2]).abs() + (last[1] - base[1]).abs() > 6
    };
    if moved {
        *lock(&BASE) = base;
        CURSOR.store(0, Ordering::Relaxed);
    }

    let reach = cfg.reach;
    // 0.9.4：进世界后前 240 tick（约 12 秒）按比例爬坡再满速。刚连上服务器
    // 那几秒主线程最忙（读日志里那条 `wrote horizon-data.bin in 30729 ms`），
    // 这时候一次钩子超 100 ms，整组就被引擎停掉，后面全没了。
    let budget = if ticks < 240 {
        (cfg.budget * ticks as usize / 240).max(32)
    } else {
        cfg.budget
    };
    let cached = offsets(reach);
    let table = &cached.1;
    if table.is_empty() {
        return;
    }

    let mut cursor = CURSOR.load(Ordering::Relaxed);
    if cursor >= table.len() {
        cursor = 0;
    }
    let end = (cursor + budget).min(table.len());
    // 0.9.4：名单拷一份到本地，读方块时不再**每个格子都锁一次 mutex**
    // （800 次/刻的锁竞争在老代码里也是实打实的开销）。
    let kinds = { lock(&KINDS).clone() };
    // 0.11.6：这一 tick 的扫描时间预算（宿主毫秒）。每读 16 格看一眼，到点就停。
    let started = host.millis();
    let mut next = cursor;
    let mut reads = 0u32;
    let mut hits = 0u32;
    let mut ore_hits = 0u32;
    let wrapped;
    let mut cycle = CYCLE.load(Ordering::Relaxed);
    {
        let mut found = lock(&FOUND);
        for idx in cursor..end {
            if idx > cursor
                && (idx - cursor) % 16 == 0
                && host.millis().saturating_sub(started) >= SLICE_MS
            {
                break;
            }
            next = idx + 1;
            let offset = &table[idx];
            let pos = [
                base[0] + offset[0],
                base[1] + offset[1],
                base[2] + offset[2],
            ];
            let Some(key) = level.block(host, pos) else {
                continue;
            };
            reads += 1;
            let Some((color, ore, portal)) = kinds
                .iter()
                .find(|kind| kind.key == key)
                .map(|kind| (kind.color, kind.ore, kind.portal))
            else {
                continue;
            };
            // 0.10.2：矿石数按"原始命中"统计，跟有没有开高亮无关 —— 这是
            // 判断服务端有没有在刷假矿的唯一依据。
            if ore {
                ore_hits += 1;
            }
            let wanted = if ore {
                cfg.ores
            } else if portal {
                cfg.portals
            } else {
                cfg.outline || cfg.shulkers_only
            };
            if !wanted {
                continue;
            }
            // 0.9.17：开了「只画潜影盒」，其它容器连记都不记，屏上只剩黄绿框。
            // 0.12.0：矿石和地狱门不受这条影响。
            if cfg.shulkers_only && !ore && !portal && color != SHULKER {
                continue;
            }
            hits += 1;
            let fresh = found.insert(
                pos,
                Found {
                    color,
                    cycle,
                    ore,
                    portal,
                },
            )
            .is_none();
            if fresh {
                REV.fetch_add(1, Ordering::Relaxed);
            }
        }
        wrapped = next > cursor && next >= table.len();
        if wrapped {
            // 一圈扫完：把两轮没再见到的东西清掉（被挖了、走出去了）。
            cycle = cycle.wrapping_add(1);
            CYCLE.store(cycle, Ordering::Relaxed);
            let before = found.len();
            found.retain(|_, entry| cycle.wrapping_sub(entry.cycle) <= 1);
            if found.len() != before {
                REV.fetch_add(1, Ordering::Relaxed);
            }
        }
        // 这一片里读到了新的矿石/箱子：表变了，下一帧必须重建（上面 insert 里已 +1）。
    }
    READS.fetch_add(reads, Ordering::Relaxed);
    HITS.fetch_add(hits, Ordering::Relaxed);
    CURSOR.store(if next >= table.len() { 0 } else { next }, Ordering::Relaxed);

    // 0.10.2：一圈扫完，算一次"矿石 / 已读方块"。真实世界这个比例是 1%~2%，
    // 反矿透会把大片石头换成矿，比例直奔三成以上 —— 那就说明客户端手里的
    // 矿石绝大部分是服务端编的，框出来只是噪声，直接停画并说明一次。
    // 累计量每 tick 都要加（早先只在收圈那一 tick 加，等于只统计了最后一片）。
    let total = CYCLE_READS.fetch_add(reads, Ordering::Relaxed) + reads;
    let ores = CYCLE_ORES.fetch_add(ore_hits, Ordering::Relaxed) + ore_hits;
    if wrapped {
        CYCLE_READS.store(0, Ordering::Relaxed);
        CYCLE_ORES.store(0, Ordering::Relaxed);
        if total >= XRAY_MIN_READS {
            let ratio = ores as f64 / total as f64;
            let now = ratio > XRAY_RATIO;
            let was = OBFUSCATED.swap(now, Ordering::Relaxed);
            if now && !was && !WARNED.swap(true, Ordering::Relaxed) {
                let pct = (ratio * 100.0).round() as i32;
                let _ = host.chat_line(Text::literal(format!(
                    "[Easy_PVE] 这一圈读到 {total} 格，其中 {pct}% 是矿石（真实世界约 1%）。\
                     服务端开了反矿透：这些是它随机刷的假矿，真矿被换成了石头。\
                     矿石框已自动停画（箱子/玩家/生物照常），想强行画可关掉「反矿透时停用矿石框」。"
                )));
            }
        }
    }
}

fn box_lines(pos: [i32; 3], color: u32, width: f32) -> [WorldLine; 12] {
    let (x0, y0, z0) = (
        pos[0] as f64 - INFLATE,
        pos[1] as f64 - INFLATE,
        pos[2] as f64 - INFLATE,
    );
    let (x1, y1, z1) = (
        pos[0] as f64 + 1.0 + INFLATE,
        pos[1] as f64 + 1.0 + INFLATE,
        pos[2] as f64 + 1.0 + INFLATE,
    );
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

/// 0.3.1：这里（渲染钩子，`&dyn ClientHost`）不调用任何宿主方法，
/// 只用 tick 里缓存好的设置和扫出来的坐标表。
/// 箱子框（outline）与矿石穿墙框（ores）分开统计、分开限流：
/// 矿石多得多，各自最多 MAX_BOXES 个，线总量仍在 2×MAX_BOXES×12 条以内（容量 4096）。
pub fn draw(host: &dyn ClientHost, event: &mut SubmitCustomGeometryEvent<'_>) {
    let cfg = cfg();
    // 0.10.2：判定服务端在反矿透时，矿石框整块不参与（那些是假矿）。
    let want_ores = cfg.ores && !(cfg.xray_off && OBFUSCATED.load(Ordering::Relaxed));
    let want_portals = cfg.portals;
    let want_chests = cfg.outline || cfg.shulkers_only;
    if !want_chests && !want_ores && !want_portals {
        NEAR.store(0, Ordering::Relaxed);
        LINES.store(0, Ordering::Relaxed);
        return;
    }
    // 一次 tick 都还没跑过就别画：世界刚加载那一刻什么都不做。
    if TICKS.load(Ordering::Relaxed) == 0 {
        return;
    }
    let camera = event.view.camera;
    let draw = cfg.draw;
    let width = cfg.width;

    // 0.9.15：条件没变就复用上一帧的线。站着不动时（最常见的情形）
    // 这里从"每帧几千次线构造"变成"一次比较 + 把同一个缓冲交出去"。
    // 0.9.16：量化步长随绘制距离走 —— 64 格时 4 格一档（走一步都不会触发重建），
    // 8 格时 1 格一档（不会把贴脸的框画丢）。
    let step = (draw / 16.0).max(1.0);
    let key = DrawKey {
        cam: [
            quant(camera[0], step),
            quant(camera[1], step),
            quant(camera[2], step),
        ],
        rev: REV.load(Ordering::Relaxed),
        ores: want_ores,
        ores_max: cfg.oremax as i64,
        portals: want_portals,
        outline: cfg.outline,
        shulkers: cfg.shulkers_only,
        draw: quant(draw, 0.01),
        width: quant(width as f64, 0.01),
    };
    let now = host.millis();
    let reuse = {
        let prev = lock(&DRAW_KEY);
        match *prev {
            Some(p) => {
                let same_shape = p.cam == key.cam
                    && p.ores == key.ores
                    && p.ores_max == key.ores_max
                    && p.portals == key.portals
                    && p.outline == key.outline
                    && p.shulkers == key.shulkers
                    && p.draw == key.draw
                    && p.width == key.width;
                // 只有"新扫到一个框"这一种变化会被 250 ms 节流挡住；
                // 相机跨档、开关或距离改了都立即重建。
                let fresh = p.rev == key.rev
                    || now.saturating_sub(LAST_BUILD.load(Ordering::Relaxed)) < REBUILD_MS;
                same_shape && fresh
            }
            None => false,
        }
    };
    if reuse {
        let lines = lock(&LINES_BUF);
        if !lines.is_empty() {
            event.draw.lines(&lines).ok();
        }
        return;
    }
    *lock(&DRAW_KEY) = Some(key);
    LAST_BUILD.store(now, Ordering::Relaxed);

    // 0.10.2：每类各挑"最近 N 个"，键是 (距离², 坐标) —— 确定性，
    // 不再从 HashMap 里随机抽 512 个再排序。
    let reach_sq = draw * draw;
    let mut chests = Nearest::new(if want_chests { MAX_BOXES } else { 0 });
    let mut ores = Nearest::new(if want_ores { cfg.oremax } else { 0 });
    let mut portals = Nearest::new(if want_portals { MAX_PORTALS } else { 0 });
    {
        let found = lock(&FOUND);
        for (pos, entry) in found.iter() {
            let slot = if entry.ore {
                &mut ores
            } else if entry.portal {
                &mut portals
            } else {
                &mut chests
            };
            if slot.max == 0 {
                continue;
            }
            let dx = pos[0] as f64 + 0.5 - camera[0];
            let dy = pos[1] as f64 + 0.5 - camera[1];
            let dz = pos[2] as f64 + 0.5 - camera[2];
            let distance = dx * dx + dy * dy + dz * dz;
            if distance > reach_sq {
                continue;
            }
            slot.push(distance, *pos, entry.color);
        }
    }
    let total = chests.len() + ores.len() + portals.len();
    if total == 0 {
        NEAR.store(0, Ordering::Relaxed);
        LINES.store(0, Ordering::Relaxed);
        lock(&LINES_BUF).clear();
        return;
    }
    NEAR.store(total as u32, Ordering::Relaxed);

    let mut lines = lock(&LINES_BUF);
    lines.clear();
    lines.reserve(total * 12);
    for (_, pos, color) in chests
        .items
        .iter()
        .chain(ores.items.iter())
        .chain(portals.items.iter())
    {
        lines.extend_from_slice(&box_lines(*pos, *color, width));
    }
    LINES.store(lines.len() as u32, Ordering::Relaxed);
    event.draw.lines(&lines).ok();
}

