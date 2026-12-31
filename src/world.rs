//! 0.9.14：结构寻找整块移除，这里只剩"脚下是什么群系"。
//!
//! 删掉的东西（都是为了找结构而生的开销）：
//!   · 标记表 MARKERS / RESOLVED 与每 20 tick 的重试、`Host::block_key` 解析；
//!   · `chest::scan` 里逐格的 "这个方块是不是结构方块" 比较与 `note()` 记账；
//!   · 要塞/末地城的体素网格扫描（每 tick 150 格 `level.block`，约 3 秒一轮）；
//!   · 守卫怪雷达（每 0.5 秒一次 `entities_in` 大盒子 + 逐只 `kind()`）；
//!   · 聊天栏的"NCLR 记下下界要塞 x y z"以及 HUD 上的要塞/结构/末地城几行。
//!
//! 留下的：群系每秒读一次脚下方块，换成中文名，左上角一行。
//! 群系是查询（`level.client_biome`），不加载区块，也不读方块网格，成本极低。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};

use mod_api::{ClientHost, GuiRenderPostEvent, Registrar, SettingSpec};

use crate::chest;

/// 群系多久刷新一次（tick）：1 秒够用，走一格才 0.2 秒。
const BIOME_EVERY: u32 = 20;

/// 常见群系的中文名；查不到就显示 id 去掉 `minecraft:` 之后的样子。
const BIOMES: &[(&str, &str)] = &[
    ("plains", "平原"),
    ("sunflower_plains", "向日葵平原"),
    ("snowy_plains", "雪原"),
    ("ice_spikes", "冰刺之地"),
    ("desert", "沙漠"),
    ("savanna", "热带草原"),
    ("savanna_plateau", "热带草原高地"),
    ("windswept_savanna", "风袭热带草原"),
    ("forest", "森林"),
    ("flower_forest", "繁花森林"),
    ("birch_forest", "桦木森林"),
    ("old_growth_birch_forest", "原始桦木森林"),
    ("dark_forest", "黑森林"),
    ("pale_garden", "苍白花园"),
    ("jungle", "丛林"),
    ("sparse_jungle", "稀疏丛林"),
    ("bamboo_jungle", "竹林"),
    ("swamp", "沼泽"),
    ("mangrove_swamp", "红树林沼泽"),
    ("river", "河流"),
    ("beach", "沙滩"),
    ("snowy_beach", "积雪山滩"),
    ("stony_shore", "石岸"),
    ("warm_ocean", "温暖海洋"),
    ("lukewarm_ocean", "温水海洋"),
    ("deep_lukewarm_ocean", "深温水海洋"),
    ("ocean", "海洋"),
    ("deep_ocean", "深海"),
    ("cold_ocean", "寒冷海洋"),
    ("deep_cold_ocean", "深寒冷海洋"),
    ("frozen_ocean", "冻洋"),
    ("deep_frozen_ocean", "深冻洋"),
    ("mushroom_fields", "蘑菇岛"),
    ("windswept_hills", "风袭丘陵"),
    ("windswept_gravelly_hills", "风袭沙砾丘陵"),
    ("windswept_forest", "风袭森林"),
    ("taiga", "针叶林"),
    ("snowy_taiga", "积雪针叶林"),
    ("old_growth_pine_taiga", "原始松木针叶林"),
    ("old_growth_spruce_taiga", "原始云杉针叶林"),
    ("badlands", "恶地"),
    ("eroded_badlands", "被风蚀的恶地"),
    ("wooded_badlands", "疏林恶地"),
    ("meadow", "草甸"),
    ("grove", "雪林"),
    ("snowy_slopes", "积雪山坡"),
    ("jagged_peaks", "尖峭山峰"),
    ("frozen_peaks", "冰封山峰"),
    ("stony_peaks", "裸岩山峰"),
    ("cherry_grove", "樱花树林"),
    ("dripstone_caves", "滴水石洞穴"),
    ("lush_caves", "繁茂洞穴"),
    ("deep_dark", "深暗之域"),
    ("the_void", "虚空"),
    ("nether_wastes", "下界荒地"),
    ("soul_sand_valley", "灵魂沙峡谷"),
    ("crimson_forest", "绯红森林"),
    ("warped_forest", "诡异森林"),
    ("basalt_deltas", "玄武岩三角洲"),
    ("the_end", "末地"),
    ("end_highlands", "末地高地"),
    ("end_midlands", "末地内陆"),
    ("small_end_islands", "末地小岛"),
    ("end_barrens", "末地荒岛"),
];

/// 当前群系（中文名）与它的原始 id。
static BIOME: LazyLock<Mutex<(String, String)>> =
    LazyLock::new(|| Mutex::new((String::new(), String::new())));
/// 显示群系开关。
static SHOW_BIOME: AtomicBool = AtomicBool::new(false);

fn lock<T>(mutex: &'static Mutex<T>) -> std::sync::MutexGuard<'static, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub fn register(r: &mut dyn Registrar) {
    let _ = r.register_setting(
        SettingSpec::toggle("biome", "显示群系", false)
            .tooltip("左上角多一行：脚下是什么群系（中文名，未收录的显示原 id）。"),
    );
}

fn chinese_biome(id: &str) -> String {
    let short = id.strip_prefix("minecraft:").unwrap_or(id);
    BIOMES
        .iter()
        .find(|(key, _)| *key == short)
        .map(|(_, name)| (*name).to_string())
        .unwrap_or_else(|| short.to_string())
}

/// 每 tick 一次：读设置（每 20 tick）与脚下群系。
pub fn tick(host: &mut dyn ClientHost) {
    let ticks = chest::ticks();
    if ticks == 0 {
        *lock(&BIOME) = (String::new(), String::new());
        return;
    }
    if ticks == 1 || ticks % 20 == 0 {
        SHOW_BIOME.store(host.setting_bool("biome").unwrap_or(false), Ordering::Relaxed);
    }
    if ticks == 1 || ticks % BIOME_EVERY == 0 {
        read_biome(host);
    }
}

/// 每秒读一次脚下的群系，换成中文名。
fn read_biome(host: &mut dyn ClientHost) {
    let Some(player) = host.local_player() else {
        return;
    };
    let Some(level) = player.level(host) else {
        return;
    };
    let Some(at) = player.entity().position(host) else {
        return;
    };
    let feet = [at[0] as i32, at[1] as i32 - 1, at[2] as i32];
    let Some(id) = level.client_biome(host, feet) else {
        return;
    };
    let name = chinese_biome(&id);
    let mut biome = lock(&BIOME);
    if biome.1 != id {
        *biome = (name, id);
    }
}

/// 左上角（接在玩家名单下面）：群系一行。
pub fn hud(_host: &dyn ClientHost, event: &mut GuiRenderPostEvent<'_>) {
    if event.gui_hidden || chest::ticks() == 0 {
        return;
    }
    if !SHOW_BIOME.load(Ordering::Relaxed) {
        return;
    }
    let size = event.batch.size();
    if size[0] < 60.0 || size[1] < 40.0 {
        return;
    }
    let biome_name = lock(&BIOME).0.clone();
    if biome_name.is_empty() {
        return;
    }
    let x = 4.0f32;
    let y = crate::players::hud_bottom().max(4.0) + 2.0;
    event
        .batch
        .text(&format!("群系 {biome_name}"), [x, y], COLOR_BIOME, true);
    crate::players::set_hud_bottom(y + 10.0);
}

const COLOR_BIOME: u32 = 0xFF_9A_E6FF;
