//! 参数菜单：屏幕上一颗「参数」按钮，点开是模组自己的设置界面。
//!
//! 0.11.2：按钮默认贴在**左侧**、竖直 42% 处（右上角留给小地图，左上角留给
//! HUD 文字），并且可以自己挪 —— 按住拖动（鼠标直接拖、触屏按住挪），松手就把
//! 左上角的屏幕比例写进 `config/easy_pve/ui.txt`，下次进世界还在原位；挪动超过
//! 6 GUI 像素才算拖，没挪动就是点一下开界面。
//!
//! 面板改成自适应：0.11.5 起**不再翻页** —— 先按屏幕高算「至少要几栏才装得下全部
//! 设置」，再把栏宽压到能塞进屏幕，所有开关/数值一屏全看到（窄屏会挤成 3 栏）。
//! 开关按钮上的字按状态上色：开=白字，关=红字。
//!
//! 0.12.9：按功能拆成 4 个分区（飞行 / 透视高亮 / 战斗辅助 / 信息生存），
//! 顶部用原版按钮做分区标签；面板只排版当前分区的设置，按屏幕宽高自动算
//! 栏数与每栏行数，一定留在屏幕里（极端小屏会自动分页），控件宽度也跟着
//! 栏宽自适应，不再出现底部被截断或文字/滑块互相挤压。
//!
//! 画什么、点在哪儿：`screen_render` 每帧把控件矩形和动作号记进 `HITS`（先清空），
//! 按下时拿 `screen.mouse` 去 `HITS` 里找 —— 屏幕上的坐标本身就是 GUI 像素，
//! 和绘制坐标同一套，不用再换算。

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;

use mod_api::{
    ClientHost, DrawContext, Flow, GuiRenderPostEvent, MouseButtonPreEvent,
    ScreenMouseButtonPressedPreEvent, ScreenMouseButtonReleasedPreEvent,
    ScreenMouseDraggedPreEvent, ScreenMouseScrolledPreEvent, ScreenRenderPostEvent, SoundPlay, Text,
    TouchInputEvent,
};

use crate::chest;
use crate::coords;
use crate::drops;
use crate::flight;
use crate::hostile;
use crate::players;
use crate::qol;

/// 本模组的 id（manifest 里的 `id`）—— 开屏幕、写设置都用它。
pub(crate) const MOD_ID: &str = "easy_pve";

/// 一行设置的控件类型。
#[derive(Clone, Copy)]
enum Kind {
    /// 开关：点一下把 `true` / `false` 翻过来。
    Toggle,
    /// 数值：原版滑块（`AbstractSliderButton` 的轨道/手柄贴图 + 拖动），
    /// 取值按 `step` 取整，夹在 `min..=max` 里（与注册时一致）。
    Range { min: f64, max: f64, step: f64 },
    /// 0.15.0：**对数刻度**滑块。0.05→200 这种跨四位数范围的设置，线性滑块
    /// 一像素挪一格，低段根本调不准（0.1 和 0.2 挤在最左边几个像素里）。
    /// 对数刻度下：位置 t 对应 `min * (max/min)^t`，低段每像素只挪一点点，
    /// 越往右跨得越大，拖到最右才是 max，保留两位小数。
    LogRange { min: f64, max: f64, step: f64 },
}

struct Row {
    key: &'static str,
    name: &'static str,
    kind: Kind,
}

const T: Kind = Kind::Toggle;
const fn r(min: f64, max: f64, step: f64) -> Kind {
    Kind::Range { min, max, step }
}
const fn rlog(min: f64, max: f64, step: f64) -> Kind {
    Kind::LogRange { min, max, step }
}

/// 4 个功能分区：每个分区只显示自己那一段设置，面板高度永远按当前分区算。
struct Section {
    name: &'static str,
    start: usize,
    len: usize,
}

const SECTIONS: &[Section] = &[
    Section { name: "飞行", start: 0, len: 6 },
    Section { name: "透视高亮", start: 6, len: 13 },
    Section { name: "战斗辅助", start: 19, len: 15 },
    Section { name: "信息生存", start: 34, len: 11 },
];

/// 全部设置项，按 4 个分区的顺序排好；分区内从上到下、从左到右。
const ROWS: &[Row] = &[
    // 飞行
    Row { key: "flight", name: "创造式飞行（自动开启）", kind: T },
    Row {
        key: "flyspeed",
        name: "飞行速度（原版 0.05）",
        // 0.15.0：上限 200，跨度太大，这里走对数刻度；步长 0.01 只用来显示两位小数。
        kind: rlog(flight::FLYSPEED_MIN, flight::FLYSPEED_MAX, 0.01),
    },
    Row { key: "remote", name: "远程服务器预测飞行（会被拉回）", kind: T },
    Row { key: "flyfight", name: "飞行时自动索敌/落刀", kind: T },
    Row { key: "auto", name: "自动前进（按住潜行才走）", kind: T },
    Row { key: "autoafk", name: "挂机（替你按住潜行、锁高度）", kind: T },
    // 透视高亮
    Row { key: "outline", name: "箱子描边", kind: T },
    Row { key: "shulkers_only", name: "只画潜影盒", kind: T },
    Row { key: "ores", name: "矿石高亮（穿墙）", kind: T },
    Row { key: "portals", name: "地狱门高亮（穿墙）", kind: T },
    Row { key: "dropnames", name: "显示掉落物名称", kind: T },
    Row {
        key: "dropdist",
        name: "掉落物名称距离（格）",
        kind: r(drops::DROP_DIST_MIN, drops::DROP_DIST_MAX, 1.0),
    },
    Row { key: "drophl", name: "掉落物高亮穿墙", kind: T },
    Row {
        key: "oremax",
        name: "矿石框上限（个）",
        kind: r(chest::ORE_MAX_MIN as f64, chest::ORE_MAX_MAX as f64, 8.0),
    },
    Row { key: "xray_off", name: "反矿透时停矿石框", kind: T },
    Row {
        key: "reach",
        name: "扫描半径（格）",
        kind: r(chest::REACH_MIN as f64, chest::REACH_MAX as f64, 4.0),
    },
    Row {
        key: "draw",
        name: "描边显示距离（格）",
        kind: r(chest::DRAW_MIN, chest::DRAW_MAX, 8.0),
    },
    Row {
        key: "width",
        name: "线宽（像素）",
        kind: r(chest::WIDTH_MIN, chest::WIDTH_MAX, 0.2),
    },
    Row {
        key: "speed",
        name: "每刻读取方块数",
        kind: r(chest::SPEED_MIN, chest::SPEED_MAX, 160.0),
    },
    // 战斗辅助
    Row { key: "hostile", name: "敌对生物红色高亮", kind: T },
    Row { key: "hbox", name: "敌对生物穿墙框", kind: T },
    Row { key: "neutral", name: "锁定中立生物（动物/末影人等）", kind: T },
    Row {
        key: "hrange",
        name: "敌对高亮距离（格）",
        kind: r(hostile::HRANGE_MIN, hostile::HRANGE_MAX, 4.0),
    },
    Row { key: "atk", name: "靠近敌对自动攻击", kind: T },
    Row { key: "pvp", name: "多人 PVP（玩家也算目标）", kind: T },
    Row {
        key: "atkrange",
        name: "自动攻击距离（格）",
        kind: r(hostile::ATK_MIN, hostile::ATK_MAX, 0.1),
    },
    Row { key: "aim", name: "出手前对准目标", kind: T },
    Row { key: "aimview", name: "瞄准时真的转动视野", kind: T },
    Row { key: "ranged", name: "远程武器辅助瞄准", kind: T },
    Row {
        key: "rrange",
        name: "远程辅助距离（格）",
        kind: r(hostile::RRANGE_MIN, hostile::RRANGE_MAX, 1.0),
    },
    Row { key: "rmark", name: "画预测弹道和落点", kind: T },
    Row { key: "smooth", name: "视角平滑（防抽搐）", kind: T },
    Row {
        key: "turn",
        name: "每 tick 最大转角（度）",
        kind: r(hostile::TURN_MIN, hostile::TURN_MAX, 1.0),
    },
    Row { key: "crit", name: "近战跳劈打暴击", kind: T },
    // 信息生存
    Row { key: "mlg", name: "落地水（自动放水+空桶装水）", kind: T },
    Row {
        key: "mlgmin",
        name: "落地水触发下落高度（格）",
        kind: r(qol::MLG_MIN_MIN, qol::MLG_MIN_MAX, 0.5),
    },
    Row { key: "players", name: "玩家雷达（穿墙）", kind: T },
    Row {
        key: "prange",
        name: "玩家雷达距离（格）",
        kind: r(players::PRANGE_MIN, players::PRANGE_MAX, 16.0),
    },
    Row { key: "selftest", name: "雷达自检（框自己）", kind: T },
    Row { key: "biome", name: "左上角显示群系", kind: T },
    Row { key: "coords", name: "玩家坐标列表", kind: T },
    Row {
        key: "coordmax",
        name: "坐标列表人数（1～32）",
        kind: r(coords::COORDMAX_MIN, coords::COORDMAX_MAX, 1.0),
    },
    Row { key: "coordconv", name: "主世界/下界坐标换算", kind: T },
    // 0.16.0：实测速度表（格/秒、格/刻、峰值、被拽回次数）。
    Row { key: "speedo", name: "实测速度表", kind: T },
    Row { key: "fog", name: "清掉坚守者黑雾", kind: T },
];

/// 行距、控件高、分区标签栏、表头表尾、一栏宽、面板内边距（GUI 像素）。
const ROW_PITCH: f32 = 20.0;
const CTL_H: f32 = 18.0;
/// 标题行下面的分隔线，以及 4 个分区标签的位置。
const SEP_Y: f32 = 22.0;
const TAB_Y: f32 = 27.0;
const TAB_H: f32 = 20.0;
/// 设置列表从面板顶部往下多少像素开始。
const ROWS_TOP: f32 = 53.0;
const FOOT_H: f32 = 30.0;
const COL_W: f32 = 296.0;
/// 栏再窄也不低于这个宽（再窄就把文字截短并缩滑块）。
const COL_W_MIN: f32 = 196.0;
const PAD: f32 = 8.0;
const MARGIN: f32 = 2.0;
const MAX_ROWS: usize = 40;
/// 开关按钮宽、滑块常规宽 / 最窄宽。
const BTN_W: f32 = 52.0;
const SLIDER_W: f32 = 128.0;
const SLIDER_W_MIN: f32 = 64.0;

/// HUD 上那颗「参数」按钮的矩形（GUI 像素）与「这一帧画出来了没有」。
static OPEN_BTN: Mutex<[f32; 4]> = Mutex::new([0.0; 4]);
/// 0.17.0：参数按钮上方那个「自动前进」按钮的矩形（GUI 像素）。
static AUTO_BTN: Mutex<[f32; 4]> = Mutex::new([0.0; 4]);
static BTN_ARMED: AtomicBool = AtomicBool::new(false);
/// HUD 尺寸（触屏的 0..1 要乘它才是 GUI 像素）。
static GUI: Mutex<[f32; 2]> = Mutex::new([0.0; 2]);
/// 按钮左上角（屏幕比例 0..1），自己拖过就存这里；`None` = 用默认位。
static BTN_POS: Mutex<Option<[f32; 2]>> = Mutex::new(None);
/// 位置文件每个世界读一次。
static POS_LOADED: AtomicBool = AtomicBool::new(false);
/// 正在拖：谁按住的、按下点、按下时的左上角、按下时刻、现在在哪儿。
#[derive(Clone, Copy)]
struct Grab {
    id: u64,
    start: [f32; 2],
    origin: [f32; 2],
    t0: u64,
    cur: [f32; 2],
}
static GRAB: Mutex<Option<Grab>> = Mutex::new(None);
/// 鼠标拖动用的伪 finger id（真触屏 id 从 0 开始，几乎不可能撞上）。
const MOUSE_ID: u64 = u64::MAX;
/// 挪多远算拖动；长按多久之后只要动一点也算。
const DRAG_SLOP: f32 = 6.0;
const DRAG_HOLD_MS: u64 = 280;

/// 当前分区与当前分区内的页码（0 起），以及每页最多几项。
static SECTION: AtomicUsize = AtomicUsize::new(0);
static PAGE: AtomicUsize = AtomicUsize::new(0);
static PER_PAGE: AtomicUsize = AtomicUsize::new(1);
/// 求关闭：按下时只能拿到 `&dyn ClientHost`，真正的关屏放到下一 tick。
static CLOSE_REQ: AtomicBool = AtomicBool::new(false);

/// 上一帧画出来的可点控件：矩形 + 动作号。
struct Hit {
    rect: [f32; 4],
    act: u32,
}

static HITS: Mutex<Vec<Hit>> = Mutex::new(Vec::new());

const ACT_CLOSE: u32 = 1;
const ACT_PREV: u32 = 2;
const ACT_NEXT: u32 = 3;
/// 0x20 + 分区号：切到第几个分区。
const ACT_TAB: u32 = 0x20;
/// 0x100 + 行号：翻这个开关。
const ACT_TOGGLE: u32 = 0x100;
/// 0x400 + 行号：原版滑块（点/拖改数值）。
const ACT_SLIDER: u32 = 0x400;

/// 原版滑块贴图（和游戏里 `AbstractSliderButton` 用同一套 GUI 精灵）。
const SPR_SLIDER: &str = "gui/sprites/widget/slider";
const SPR_SLIDER_HI: &str = "gui/sprites/widget/slider_highlighted";
const SPR_HANDLE: &str = "gui/sprites/widget/slider_handle";
const SPR_HANDLE_HI: &str = "gui/sprites/widget/slider_handle_highlighted";
/// 正在拖的滑块：(全局行号, 轨道矩形)。
static SLIDER_DRAG: Mutex<Option<(usize, [f32; 4])>> = Mutex::new(None);
/// 这次拖动是触屏发起的（触屏时 tick 里别拿鼠标光标去覆盖手指位置）。
static SLIDER_TOUCH: AtomicBool = AtomicBool::new(false);

fn lock<T>(m: &'static Mutex<T>) -> std::sync::MutexGuard<'static, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn inside(rect: [f32; 4], p: [f32; 2]) -> bool {
    p[0] >= rect[0] && p[1] >= rect[1] && p[0] <= rect[0] + rect[2] && p[1] <= rect[1] + rect[3]
}

/// 原版 UI 点击音效（只放给本机，`SimpleSoundInstance.forUI`）。
///
/// 用得是 `play_local_sound`（取 `&self`），所以屏幕/鼠标/触屏钩子里都能直接调，
/// 声音排队到下一次音频更新才播。
fn click(host: &dyn ClientHost) {
    let _ = host.play_local_sound(&SoundPlay::ui("minecraft:ui.button.click"), 0);
}

/// 夹在屏幕里（留 2 像素边），返回左上角。
fn clamp_pos(pos: [f32; 2], size: [f32; 2], btn: [f32; 2]) -> [f32; 2] {
    [
        pos[0].clamp(2.0, (size[0] - btn[0] - 2.0).max(2.0)),
        pos[1].clamp(2.0, (size[1] - btn[1] - 2.0).max(2.0)),
    ]
}

/// 默认位：左侧、竖直 42% —— 躲开左上角的 HUD 文字（雷达/敌对数）和右上角小地图。
/// 0.12.1：左上角文字变长时，按钮自动让到文字下方，不再压在坐标/换算那几行上。
fn default_pos(size: [f32; 2], btn: [f32; 2]) -> [f32; 2] {
    let below_text = players::hud_bottom() + 6.0;
    let y = (size[1] * 0.42).max(below_text);
    clamp_pos([6.0, y], size, btn)
}

fn active_section() -> usize {
    SECTION.load(Ordering::Relaxed).min(SECTIONS.len().saturating_sub(1))
}

fn section_rows(sec: usize) -> &'static [Row] {
    let s = &SECTIONS[sec.min(SECTIONS.len().saturating_sub(1))];
    &ROWS[s.start..s.start + s.len]
}

fn pages() -> usize {
    let per = PER_PAGE.load(Ordering::Relaxed).max(1);
    let sec = active_section();
    SECTIONS[sec].len.div_ceil(per).max(1)
}

/// 当前分区的布局结果：面板矩形、每栏宽度、栏数、每栏行数、每页容量。
struct Layout {
    rect: [f32; 4],
    col_w: f32,
    rows: usize,
    capacity: usize,
}

/// 只给当前分区的 n 项设置排版：
/// - 固定预留标题 + 分区标签 + 页脚，剩下高度能放 `rows_cap` 行；
/// - 按 n 决定需要几栏（不超过屏幕宽能容纳的栏数），紧接着算每栏行数；
/// - 极端小屏（栏数×行数仍不够）时 `capacity` 小于 n，界面自动分页；
/// - 面板高度严格 ≤ 屏幕高度，宽度严格 ≤ 屏幕宽度，永远居中不越界。
fn layout(size: [f32; 2], n: usize) -> Layout {
    let max_w = (size[0] - MARGIN * 2.0).max(140.0);
    let avail_h = (size[1] - MARGIN * 2.0 - ROWS_TOP - FOOT_H).max(ROW_PITCH);
    let rows_cap = ((avail_h / ROW_PITCH).floor() as usize).clamp(1, MAX_ROWS);
    let cols_cap = (((max_w - PAD) / (COL_W_MIN + PAD)).floor() as usize).max(1);
    let cols = if n == 0 {
        1
    } else if n <= rows_cap * cols_cap {
        n.div_ceil(rows_cap).clamp(1, cols_cap)
    } else {
        cols_cap
    };
    let capacity = (cols * rows_cap).max(1);
    let col_w = (((max_w - PAD) / cols as f32) - PAD).clamp(120.0, COL_W);
    let w = cols as f32 * col_w + PAD * (cols as f32 + 1.0);
    let rows = if n > capacity {
        rows_cap
    } else {
        n.div_ceil(cols).clamp(1, rows_cap)
    };
    let h = ROWS_TOP + rows as f32 * ROW_PITCH + FOOT_H;
    let x = ((size[0] - w) * 0.5).clamp(MARGIN, (size[0] - w - MARGIN).max(MARGIN));
    let y = ((size[1] - h) * 0.5).clamp(MARGIN, (size[1] - h - MARGIN).max(MARGIN));
    Layout {
        rect: [x, y, w, h],
        col_w,
        rows,
        capacity,
    }
}

/// 文字超过 `max_w` 就截短并加省略号（窄屏/多栏时防止压到右边控件上）。
fn fit_label(draw: &dyn DrawContext, name: &str, max_w: f32) -> String {
    if draw.text_width(name) <= max_w {
        return name.to_string();
    }
    let ell = "…";
    let ell_w = draw.text_width(ell);
    if max_w <= ell_w {
        return ell.to_string();
    }
    let chars: Vec<char> = name.chars().collect();
    let mut lo = 0usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = (lo + hi + 1) / 2;
        let cand: String = chars[..mid].iter().collect();
        if draw.text_width(&cand) + ell_w <= max_w {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let mut out: String = chars[..lo].iter().collect();
    out.push_str(ell);
    out
}

// ---------------------------------------------------------------- HUD 按钮

/// 按钮该在哪儿：拖动中跟手指走，否则用存下来的锚点，再否则默认位。
fn anchor(size: [f32; 2], btn: [f32; 2]) -> [f32; 2] {
    if let Some(g) = *lock(&GRAB) {
        return clamp_pos(
            [
                g.origin[0] + g.cur[0] - g.start[0],
                g.origin[1] + g.cur[1] - g.start[1],
            ],
            size,
            btn,
        );
    }
    match *lock(&BTN_POS) {
        Some(p) => clamp_pos([p[0] * size[0], p[1] * size[1]], size, btn),
        None => default_pos(size, btn),
    }
}

/// `gui_render_post`：画「参数」按钮（原版九宫格），点一下开设置界面。
///
/// 只有在世界里、世界上没盖界面时才画 —— 盖着任何界面（背包/暂停/别的模组
/// 的整屏）时 `observed_screen_id()` 非空，按钮连点击一起消失。
pub fn button(host: &dyn ClientHost, event: &mut GuiRenderPostEvent<'_>) {
    if event.gui_hidden || host.observed_screen_id().is_some() || host.local_player().is_none() {
        BTN_ARMED.store(false, Ordering::Relaxed);
        *lock(&AUTO_BTN) = [0.0; 4];
        return;
    }
    let size = event.batch.size();
    if size[0] < 120.0 || size[1] < 60.0 {
        BTN_ARMED.store(false, Ordering::Relaxed);
        *lock(&AUTO_BTN) = [0.0; 4];
        return;
    }
    *lock(&GUI) = size;
    let label = "参数";
    let dragging = lock(&GRAB).is_some();
    let w = (event.batch.text_width(label) + 20.0).max(54.0);
    let p = anchor(size, [w, 20.0]);
    let rect = [p[0], p[1], w, 20.0];
    // 拖着的时候亮着，等于"手里就是它"的提示。
    let _ = event
        .batch
        .widget_button(rect, &Text::literal(label), true, dragging);
    *lock(&OPEN_BTN) = rect;
    // 0.17.0：参数按钮正上方再挂一个「自动前进」，同样用原版 widget_button 画。
    // 开着的时候是高亮态，一眼能看出现在到底在不在自动走。
    let auto_on = crate::auto::on(host);
    // 0.17.1：三态 —— 关 / 开（要按潜行）/ 挂机（替你按潜行并锁高度）。
    let auto_label = if crate::auto::afk(host) {
        "自动前进·挂机"
    } else if auto_on {
        "自动前进·开"
    } else {
        "自动前进"
    };
    let aw = (event.batch.text_width(auto_label) + 20.0).max(64.0);
    let ay = (rect[1] - 24.0).max(2.0);
    let arect = [rect[0], ay, aw, 20.0];
    let _ = event
        .batch
        .widget_button(arect, &Text::literal(auto_label), true, auto_on);
    *lock(&AUTO_BTN) = arect;
    BTN_ARMED.store(true, Ordering::Relaxed);
}

/// 打开本模组自己的屏幕；开得起来就把这一下吃掉。
fn open(host: &mut dyn ClientHost) -> Flow {
    BTN_ARMED.store(false, Ordering::Relaxed);
    if host.mod_screen_open(MOD_ID) {
        PAGE.store(0, Ordering::Relaxed);
        *lock(&SLIDER_DRAG) = None;
        SLIDER_TOUCH.store(false, Ordering::Relaxed);
        *lock(&HITS) = Vec::new();
        Flow::Cancel
    } else {
        Flow::Continue
    }
}

/// 按下落在按钮上：抓住它（先不开界面，抬手才算点按）。
fn begin(id: u64, at: [f32; 2], host: &dyn ClientHost) {
    let [bx, by, bw, bh] = *lock(&OPEN_BTN);
    if bw <= 0.0 || !inside([bx, by, bw, bh], at) {
        return;
    }
    // 按下去就响一声，和原版按钮一样。
    click(host);
    *lock(&GRAB) = Some(Grab {
        id,
        start: at,
        origin: [bx, by],
        t0: host.millis(),
        cur: at,
    });
}

/// 抬手：挪过位置就存下来，没挪过当点按打开界面。
fn end_grabbing(host: &mut dyn ClientHost, id: u64, at: [f32; 2]) -> Option<Flow> {
    let Some(g) = *lock(&GRAB) else {
        return None;
    };
    if g.id != id {
        return None;
    }
    *lock(&GRAB) = None;
    let size = *lock(&GUI);
    if size[0] <= 0.0 {
        return Some(open(host));
    }
    let dx = at[0] - g.start[0];
    let dy = at[1] - g.start[1];
    let moved = (dx * dx + dy * dy).sqrt();
    let held = host.millis().saturating_sub(g.t0);
    let dragged = moved > DRAG_SLOP || (held >= DRAG_HOLD_MS && moved > 2.0);
    if !dragged {
        return Some(open(host));
    }
    let btn = {
        let [_, _, w, h] = *lock(&OPEN_BTN);
        [w.max(54.0), h.max(20.0)]
    };
    let pos = clamp_pos([g.origin[0] + dx, g.origin[1] + dy], size, btn);
    let normal = [
        (pos[0] / size[0]).clamp(0.0, 1.0),
        (pos[1] / size[1]).clamp(0.0, 1.0),
    ];
    *lock(&BTN_POS) = Some(normal);
    save_pos(host, normal);
    Some(Flow::Cancel)
}

/// 鼠标：按下抓、拖动跟（tick 里轮询光标）、抬手存或开。
pub fn mouse(host: &mut dyn ClientHost, event: &mut MouseButtonPreEvent) -> Flow {
    if event.button != 0 || !BTN_ARMED.load(Ordering::Relaxed) {
        return Flow::Continue;
    }
    let cursor = host.cursor();
    if event.pressed {
        if lock(&GRAB).is_some() {
            return Flow::Continue;
        }
        let [ax, ay, aw, ah] = *lock(&AUTO_BTN);
        if aw > 0.0 && inside([ax, ay, aw, ah], cursor) {
            crate::auto::toggle(host);
            return Flow::Cancel;
        }
        let [bx, by, bw, bh] = *lock(&OPEN_BTN);
        if bw > 0.0 && inside([bx, by, bw, bh], cursor) {
            begin(MOUSE_ID, cursor, host);
            return Flow::Cancel;
        }
        return Flow::Continue;
    }
    match end_grabbing(host, MOUSE_ID, cursor) {
        Some(f) => f,
        None => Flow::Continue,
    }
}

/// 触屏：按下抓、move 跟、抬起存或开。
pub fn touch(host: &mut dyn ClientHost, event: &mut TouchInputEvent) -> Flow {
    let gui = *lock(&GUI);
    if gui[0] <= 0.0 {
        return Flow::Continue;
    }
    let at = [event.point[0] * gui[0], event.point[1] * gui[1]];
    // 0.12.5：参数面板开着时，触屏按/拖/抬直接操作控件（和鼠标同一套逻辑）。
    if host.mod_screen() == Some(MOD_ID) {
        return match event.phase {
            0 => {
                let hit = {
                    let hits = lock(&HITS);
                    hits.iter()
                        .find(|h| inside(h.rect, at))
                        .map(|h| (h.rect, h.act))
                };
                if let Some((rect, act)) = hit {
                    click(host);
                    let _ = tap_action(host, act, rect, at, true);
                    Flow::Cancel
                } else {
                    Flow::Continue
                }
            }
            1 => {
                let Some((idx, rect)) = *lock(&SLIDER_DRAG) else {
                    return Flow::Continue;
                };
                let Some(row) = ROWS.get(idx) else {
                    return Flow::Continue;
                };
                if let Kind::Range { min, max, step } | Kind::LogRange { min, max, step } =
                    row.kind
                {
                    let log = matches!(row.kind, Kind::LogRange { .. });
                    apply_slider(host, row.key, rect, at[0], min, max, step, log);
                    return Flow::Cancel;
                }
                Flow::Continue
            }
            _ => {
                if lock(&SLIDER_DRAG).take().is_some() {
                    Flow::Cancel
                } else {
                    Flow::Continue
                }
            }
        };
    }
    if !BTN_ARMED.load(Ordering::Relaxed) {
        return Flow::Continue;
    }
    match event.phase {
        0 => {
            if lock(&GRAB).is_some() {
                return Flow::Continue;
            }
            let [ax, ay, aw, ah] = *lock(&AUTO_BTN);
            if aw > 0.0 && inside([ax, ay, aw, ah], at) {
                crate::auto::toggle(host);
                return Flow::Cancel;
            }
            let [bx, by, bw, bh] = *lock(&OPEN_BTN);
            if bw > 0.0 && inside([bx, by, bw, bh], at) {
                begin(event.id, at, host);
                return Flow::Cancel;
            }
            Flow::Continue
        }
        1 => {
            let mut slot = lock(&GRAB);
            match slot.as_mut() {
                Some(g) if g.id == event.id => {
                    g.cur = at;
                    Flow::Cancel
                }
                _ => Flow::Continue,
            }
        }
        _ => match end_grabbing(host, event.id, at) {
            Some(f) => f,
            None => Flow::Continue,
        },
    }
}

/// 每个客户端 tick：换世界读一次位置、鼠标拖动时轮询光标、落地「关闭」。
pub fn tick(host: &mut dyn ClientHost) {
    if chest::ticks() == 1 {
        POS_LOADED.store(false, Ordering::Relaxed);
        *lock(&GRAB) = None;
        *lock(&SLIDER_DRAG) = None;
    }
    // 0.12.5：鼠标拖着滑块时，tick 里跟着光标刷新（不依赖拖动事件是否派发）。
    if let Some((idx, rect)) = *lock(&SLIDER_DRAG)
        && !SLIDER_TOUCH.load(Ordering::Relaxed)
        && host.observed_screen_id().is_some()
        && let Some(row) = ROWS.get(idx)
        && let Kind::Range { min, max, step } | Kind::LogRange { min, max, step } = row.kind
    {
        let log = matches!(row.kind, Kind::LogRange { .. });
        let cur = host.cursor();
        // 触屏拖的时候光标不动，只有真的在矩形附近变化时才用光标覆盖。
        if cur[0] >= rect[0] - 24.0 && cur[0] <= rect[0] + rect[2] + 24.0 {
            apply_slider(host, row.key, rect, cur[0], min, max, step, log);
        }
    }
    if host.mod_screen() != Some(MOD_ID) {
        *lock(&SLIDER_DRAG) = None;
    }
    if !POS_LOADED.swap(true, Ordering::Relaxed) {
        *lock(&BTN_POS) = load_pos(host);
    }
    if let Some(g) = *lock(&GRAB) {
        if g.id == MOUSE_ID {
            let cur = host.cursor();
            if let Some(slot) = lock(&GRAB).as_mut() {
                slot.cur = cur;
            }
        }
        // 抬手事件丢了（切后台、失焦）别把按钮永久卡在拖动态。
        if host.millis().saturating_sub(g.t0) > 20_000 {
            *lock(&GRAB) = None;
        }
    }
    if CLOSE_REQ.swap(false, Ordering::Relaxed) {
        host.mod_screen_close(MOD_ID);
        BTN_ARMED.store(false, Ordering::Relaxed);
    }
}

// ---------------------------------------------------------------- 位置存档

/// 按钮位置存在模组自己的 config 目录里（`ConfigFiles` 服务，路径必须归本 mod）。
const UI_PATH: &str = "easy_pve/ui.txt";

fn load_pos(host: &dyn ClientHost) -> Option<[f32; 2]> {
    let path = mod_api::ConfigPath::new(UI_PATH).ok()?;
    let bytes = host.config_files().read(&path).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    let mut x: Option<f32> = None;
    let mut y: Option<f32> = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(v) = line.strip_prefix("btn_x=") {
            x = v.trim().parse::<f32>().ok();
        } else if let Some(v) = line.strip_prefix("btn_y=") {
            y = v.trim().parse::<f32>().ok();
        }
    }
    let (x, y) = (x?, y?);
    if x.is_finite() && y.is_finite() {
        Some([x.clamp(0.0, 1.0), y.clamp(0.0, 1.0)])
    } else {
        None
    }
}

fn save_pos(host: &dyn ClientHost, pos: [f32; 2]) {
    let Ok(path) = mod_api::ConfigPath::new(UI_PATH) else {
        return;
    };
    let text = format!("btn_x={:.5}\nbtn_y={:.5}\n", pos[0], pos[1]);
    let _ = host.config_files().write(&path, text.as_bytes());
}

// ---------------------------------------------------------------- 设置界面

/// 是不是本模组自己的屏幕（`screen.id` 是 `mod`，属主是本模组）。
fn ours(host: &dyn ClientHost, screen: &mod_api::ScreenView<'_>) -> bool {
    screen.id == "mod" && host.mod_screen() == Some(MOD_ID)
}

pub fn screen_render(host: &dyn ClientHost, event: &mut ScreenRenderPostEvent<'_>) {
    if !ours(host, event.screen) {
        return;
    }
    let draw = &mut *event.draw;
    let size = draw.size();
    *lock(&GUI) = size;

    let sec = active_section();
    let sec_info = &SECTIONS[sec];
    let rows_all = section_rows(sec);
    let lay = layout(size, rows_all.len());
    let [x, y, w, h] = lay.rect;
    let col_w = lay.col_w;
    let rows_per_col = lay.rows;
    PER_PAGE.store(lay.capacity, Ordering::Relaxed);
    let total_pages = rows_all.len().div_ceil(lay.capacity).max(1);
    let page = PAGE.load(Ordering::Relaxed).min(total_pages - 1);
    PAGE.store(page, Ordering::Relaxed);
    let page_start = page * lay.capacity;
    let page_end = (page_start + lay.capacity).min(rows_all.len());

    let mut hits = lock(&HITS);
    hits.clear();

    // 底板与边框：半透明黑 + 一圈灰线，和原版面板一个味道。
    draw.fill([x, y, w, h], 0xF0101010);
    draw.fill([x, y, w, 1.0], 0xFF505050);
    draw.fill([x, y + h - 1.0, w, 1.0], 0xFF505050);
    draw.fill([x, y, 1.0, h], 0xFF505050);
    draw.fill([x + w - 1.0, y, 1.0, h], 0xFF505050);

    // 标题行：左边模组名，右边总项数（窄屏自动截短）。
    let title = "Easy_PVE 参数";
    draw.text(title, [x + PAD, y + 7.0], 0xFFFFFFFF, true);
    let counter = format!("共 {} 项 · 4 个分区", ROWS.len());
    let max_cw = (w - PAD * 2.0 - draw.text_width(title) - 8.0).max(16.0);
    let counter = fit_label(draw, &counter, max_cw);
    let cw = draw.text_width(&counter);
    draw.text(&counter, [x + w - PAD - cw, y + 7.0], 0xFFA0A0A0, false);
    draw.fill([x + PAD, y + SEP_Y, w - PAD * 2.0, 1.0], 0xFF404040);

    // 4 个功能分区标签（原版按钮；当前分区高亮）。
    let tab_gap = 4.0;
    let tab_w = ((w - PAD * 2.0 - tab_gap * (SECTIONS.len() as f32 - 1.0))
        / SECTIONS.len() as f32)
        .max(24.0);
    for (i, s) in SECTIONS.iter().enumerate() {
        let rect = [
            x + PAD + i as f32 * (tab_w + tab_gap),
            y + TAB_Y,
            tab_w,
            TAB_H,
        ];
        let _ = draw.widget_button(rect, &Text::literal(s.name), true, i == sec);
        hits.push(Hit {
            rect,
            act: ACT_TAB + i as u32,
        });
    }

    let base = sec_info.start + page_start;
    for (j, row) in rows_all[page_start..page_end].iter().enumerate() {
        let col = j / rows_per_col;
        let line = j % rows_per_col;
        let cx = x + PAD + col as f32 * (col_w + PAD);
        let cy = y + ROWS_TOP + line as f32 * ROW_PITCH;
        let left = cx + 4.0;
        let right = cx + col_w - 4.0;
        let idx = base + j;
        match row.kind {
            Kind::Toggle => {
                let rect = [right - BTN_W, cy, BTN_W, CTL_H];
                let label = fit_label(draw, row.name, (rect[0] - 6.0 - left).max(12.0));
                draw.text(&label, [left, cy + 5.0], 0xFFE8E8E8, false);
                let on = host.setting_bool(row.key).unwrap_or(false);
                // 0.11.5：状态直接写在按钮文字上 —— 开=白字，关=红字。
                let label = toggle_label(on);
                let _ = draw.widget_button(rect, &label, true, on);
                hits.push(Hit {
                    rect,
                    act: ACT_TOGGLE + idx as u32,
                });
            }
            Kind::Range { min, max, step } | Kind::LogRange { min, max, step } => {
                let log = matches!(row.kind, Kind::LogRange { .. });
                // 0.12.5：数值一律用原版滑块；0.12.9 起宽度随栏宽/标签长度自适应，
                // 窄栏也能完整显示，不会压到文字或越出面板。
                let inner = (right - left).max(60.0);
                let label_w = draw.text_width(row.name);
                let max_by_label = (inner - label_w - 8.0).max(SLIDER_W_MIN);
                let max_by_room = (inner - 40.0).max(SLIDER_W_MIN);
                let sw = SLIDER_W
                    .min(max_by_label)
                    .min(max_by_room)
                    .max(SLIDER_W_MIN);
                let label = fit_label(draw, row.name, (right - sw - 6.0 - left).max(12.0));
                draw.text(&label, [left, cy + 5.0], 0xFFE8E8E8, false);

                let cur = host.setting_f64(row.key).unwrap_or(min);
                let rect = [right - sw, cy, sw, CTL_H];
                let t = norm_of(cur, min, max, log);
                let dragging = matches!(*lock(&SLIDER_DRAG), Some((i, _)) if i == idx);
                let hover = inside(rect, host.cursor());
                let (track, handle) = if dragging {
                    (SPR_SLIDER, SPR_HANDLE_HI)
                } else if hover {
                    (SPR_SLIDER_HI, SPR_HANDLE_HI)
                } else {
                    (SPR_SLIDER, SPR_HANDLE)
                };
                draw.gui_nine_slice(track, rect, 0xFFFF_FFFF);
                let hx = rect[0] + (t * (sw - 8.0)).floor();
                draw.gui_nine_slice(handle, [hx, rect[1], 8.0, CTL_H], 0xFFFF_FFFF);
                let txt = fmt_num(cur, step);
                let tw = draw.text_width(&txt);
                draw.text(
                    &txt,
                    [rect[0] + (sw - tw) * 0.5, cy + 5.0],
                    0xFFFF_FFFF,
                    false,
                );
                hits.push(Hit {
                    rect,
                    act: ACT_SLIDER + idx as u32,
                });
            }
        }
    }

    // 页脚：左侧是提示或翻页按钮（极端小屏才需要），右侧关闭。
    let footer_top = y + h - FOOT_H;
    let fy = footer_top + 5.0;
    let close_w = if w >= 220.0 { 64.0 } else { 44.0 };
    let close = [x + w - PAD - close_w, fy, close_w, 20.0];
    let _ = draw.widget_button(close, &Text::literal("关闭"), true, false);
    hits.push(Hit {
        rect: close,
        act: ACT_CLOSE,
    });

    let left_area = (close[0] - 6.0 - (x + PAD)).max(16.0);
    if total_pages > 1 {
        let ptext = format!("{}/{}", page + 1, total_pages);
        let ptw = draw.text_width(&ptext);
        let bw = ((left_area - ptw - 12.0) * 0.5).clamp(28.0, 48.0);
        let prev = [x + PAD, fy, bw, 20.0];
        let next = [prev[0] + bw + 4.0, fy, bw, 20.0];
        let _ = draw.widget_button(prev, &Text::literal("上一页"), page > 0, false);
        let _ = draw.widget_button(next, &Text::literal("下一页"), page + 1 < total_pages, false);
        hits.push(Hit {
            rect: prev,
            act: ACT_PREV,
        });
        hits.push(Hit {
            rect: next,
            act: ACT_NEXT,
        });
        if next[0] + bw + 8.0 + ptw <= close[0] - 4.0 {
            draw.text(
                &ptext,
                [next[0] + bw + 8.0, fy + 6.0],
                0xFFA0A0A0,
                false,
            );
        }
    } else {
        let hint = fit_label(
            draw,
            "开=白 · 关=红 · 拖滑块调数值",
            (left_area - 4.0).max(12.0),
        );
        draw.text(&hint, [x + PAD, fy + 6.0], 0xFF808080, false);
    }
}

/// 开关按钮上的字：开=原版白字，关=红色（只改组件样式，按钮本身还是原版控件）。
fn toggle_label(on: bool) -> Text {
    if on {
        return Text::literal("开");
    }
    let mut style = mod_api::text::TextStyle::default();
    style.color = Some("#FF5555".to_string());
    Text::literal("关").with_style(style)
}

/// 数值显示：整数项不带小数点，小数项按步长给位（0.1 / 0.2 → 一位）。
fn fmt_num(v: f64, step: f64) -> String {
    if (v - v.round()).abs() < 1e-6 && step >= 1.0 {
        format!("{}", v.round() as i64)
    } else if step >= 0.1 {
        format!("{v:.1}")
    } else {
        format!("{v:.2}")
    }
}

/// 切换分区：重置该分区内的页码，并结束正在拖的滑块。
fn switch_section(sec: usize) {
    let sec = sec.min(SECTIONS.len().saturating_sub(1));
    SECTION.store(sec, Ordering::Relaxed);
    PAGE.store(0, Ordering::Relaxed);
    *lock(&SLIDER_DRAG) = None;
    SLIDER_TOUCH.store(false, Ordering::Relaxed);
}

/// 当前分区内翻页（只在极端小屏需要分页时才有第二页）。
fn turn_page(delta: isize) {
    let total = pages().max(1);
    let cur = PAGE.load(Ordering::Relaxed).min(total - 1);
    let next = if delta < 0 {
        cur.saturating_sub(1)
    } else {
        (cur + 1).min(total - 1)
    };
    if next != cur {
        PAGE.store(next, Ordering::Relaxed);
        *lock(&SLIDER_DRAG) = None;
        SLIDER_TOUCH.store(false, Ordering::Relaxed);
    }
}

/// 执行一次点击动作（鼠标和触屏共用）；返回是否命中有效控件。
fn tap_action(
    host: &dyn ClientHost,
    act: u32,
    rect: [f32; 4],
    p: [f32; 2],
    touch: bool,
) -> bool {
    match act {
        ACT_CLOSE => {
            CLOSE_REQ.store(true, Ordering::Relaxed);
            true
        }
        ACT_PREV => {
            turn_page(-1);
            true
        }
        ACT_NEXT => {
            turn_page(1);
            true
        }
        _ if (ACT_TAB..ACT_TAB + SECTIONS.len() as u32).contains(&act) => {
            switch_section((act - ACT_TAB) as usize);
            true
        }
        _ => {
            let idx = (act & 0xFF) as usize;
            let Some(row) = ROWS.get(idx) else {
                return false;
            };
            match row.kind {
                Kind::Toggle => {
                    let on = host.setting_bool(row.key).unwrap_or(false);
                    host.set_setting(MOD_ID, row.key, if on { "false" } else { "true" });
                    true
                }
                Kind::Range { min, max, step } | Kind::LogRange { min, max, step }
                    if act & 0xF00 == ACT_SLIDER =>
                {
                    // 点滑块轨道：立刻按落点算值，并记住这次拖动。
                    let log = matches!(row.kind, Kind::LogRange { .. });
                    SLIDER_TOUCH.store(touch, Ordering::Relaxed);
                    *lock(&SLIDER_DRAG) = Some((idx, rect));
                    apply_slider(host, row.key, rect, p[0], min, max, step, log);
                    true
                }
                Kind::Range { .. } | Kind::LogRange { .. } => false,
            }
        }
    }
}

/// 屏幕上按下鼠标：命中上一帧画出来的控件就执行，越界的点击一并吃掉。
pub fn screen_press(
    host: &dyn ClientHost,
    event: &mut ScreenMouseButtonPressedPreEvent<'_>,
) -> Flow {
    if event.button != 0 || !ours(host, event.screen) {
        return Flow::Continue;
    }
    let p = event.screen.mouse;
    let hit = {
        let hits = lock(&HITS);
        hits.iter()
            .find(|h| inside(h.rect, p))
            .map(|h| (h.rect, h.act))
    };
    let Some((hit_rect, act)) = hit else {
        return Flow::Cancel;
    };
    // 点到控件上就响一声（原版界面点击音）。
    click(host);
    let _ = tap_action(host, act, hit_rect, p, false);
    // 界面上点完不让它再落到别的控件上（也不触发拖拽）。
    Flow::Cancel
}

/// 数值 → 滑块位置（0..1）。线性就是简单归一，对数走 `ln` 比值。
fn norm_of(v: f64, min: f64, max: f64, log: bool) -> f32 {
    if !(max > min) {
        return 0.0;
    }
    let t = if log {
        let lo = min.max(1e-6);
        ((v.max(lo) / lo).ln() / (max.max(lo * 1.000_001) / lo).ln()).clamp(0.0, 1.0)
    } else {
        ((v - min) / (max - min)).clamp(0.0, 1.0)
    };
    t as f32
}

/// 把鼠标 x 换算成滑块值并按 `step` 取整（和原版 `setValueFromMouse` 一样，
/// 轨道左右各留 4 像素给手柄）。`log` 时按对数刻度取值，保留两位小数。
fn slider_from_x(rect: [f32; 4], mx: f32, min: f64, max: f64, step: f64, log: bool) -> f64 {
    let t = ((mx - (rect[0] + 4.0)) / (rect[2] - 8.0).max(1.0)).clamp(0.0, 1.0) as f64;
    if log {
        let lo = min.max(1e-6);
        let v = lo * (max.max(lo * 1.000_001) / lo).powf(t);
        return ((v.clamp(min, max) * 100.0).round() / 100.0).clamp(min, max);
    }
    let steps = ((t * (max - min)) / step.max(1e-9)).round();
    ((min + steps * step).clamp(min, max) * 10000.0).round() / 10000.0
}

fn apply_slider(
    host: &dyn ClientHost,
    key: &str,
    rect: [f32; 4],
    mx: f32,
    min: f64,
    max: f64,
    step: f64,
    log: bool,
) {
    let v = slider_from_x(rect, mx, min, max, step, log);
    // 对数值一律两位小数（0.05～200 之间没有更细的意义）。
    let txt = if log {
        format!("{v:.2}")
    } else {
        fmt_num(v, step)
    };
    let now = host.setting_f64(key).map(|c| if log { format!("{c:.2}") } else { fmt_num(c, step) });
    if now != Some(txt.clone()) {
        host.set_setting(MOD_ID, key, &txt);
    }
}

/// 鼠标按住拖动：正在拖的滑块跟着鼠标 x 走（比上一帧值变了才写设置）。
pub fn screen_drag(host: &dyn ClientHost, event: &mut ScreenMouseDraggedPreEvent<'_>) -> Flow {
    if event.button != 0 || !ours(host, event.screen) {
        return Flow::Continue;
    }
    let Some((idx, rect)) = *lock(&SLIDER_DRAG) else {
        return Flow::Continue;
    };
    let Some(row) = ROWS.get(idx) else {
        return Flow::Continue;
    };
    if let Kind::Range { min, max, step } | Kind::LogRange { min, max, step } = row.kind {
        let log = matches!(row.kind, Kind::LogRange { .. });
        apply_slider(host, row.key, rect, event.screen.mouse[0], min, max, step, log);
        return Flow::Cancel;
    }
    Flow::Continue
}

/// 鼠标抬手：结束滑块拖动。
pub fn screen_release(
    _host: &dyn ClientHost,
    event: &mut ScreenMouseButtonReleasedPreEvent<'_>,
) -> Flow {
    if event.button != 0 {
        return Flow::Continue;
    }
    if lock(&SLIDER_DRAG).take().is_some() {
        SLIDER_TOUCH.store(false, Ordering::Relaxed);
        Flow::Cancel
    } else {
        Flow::Continue
    }
}

/// 滚轮翻页（只在极端小屏出现多页时切换当前分区的页）。
pub fn screen_scroll(host: &dyn ClientHost, event: &mut ScreenMouseScrolledPreEvent<'_>) -> Flow {
    if !ours(host, event.screen) {
        return Flow::Continue;
    }
    if event.scroll[1] < 0.0 {
        turn_page(1);
    } else if event.scroll[1] > 0.0 {
        turn_page(-1);
    }
    Flow::Cancel
}
