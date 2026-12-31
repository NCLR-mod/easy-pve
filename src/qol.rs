//! 0.12.8：落地水（服务端半执行，单人 / 自己开的服务器生效）。
//!
//! - 下落过程中，用「已经下落的距离 + 脚下到地面的剩余高度」预测这一跳落地会不会摔伤；
//!   一旦预测会摔伤、且背包里有水桶，就立刻在落点上方放水，不再等快贴地才放 ——
//!   远距离提前最高约 25 格（几 tick），近距离起跳就开始预测，避免服务端/联机延迟
//!   造成"人都落地了水才出来"。
//! - 空桶在身上、且附近 4 格内有水源时，每 10 tick 自动把水源收进水桶。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

use mod_api::{
    backend_of, BlockKey, BlockState, BlockUpdateFlags, Host, Identifier, ItemKey, ItemStack,
    PlayerRef, PlayerTickPreEvent, Registrar, ServerHost, SettingSpec,
};

use crate::chest;

/// 落地水触发所需的最小预计下落高度（格）：原版下落超过 3 格才掉血。
pub(crate) const MLG_MIN_MIN: f64 = 2.0;
pub(crate) const MLG_MIN_MAX: f64 = 20.0;
pub(crate) const MLG_MIN_DEFAULT: f64 = 3.0;
const MLG_MIN_STEP: f64 = 0.5;

/// 往下最多看多少格来找落点；越早看到就能越早放水。
const MLG_SCAN: i32 = 25;
/// 附近找水源的半径（格）。
const REFILL_RANGE: i32 = 4;
/// 空桶自动装水每多少 tick 试一次。
const REFILL_EVERY: u32 = 10;
/// 每个玩家的下落状态多久没再 tick 就当离线清掉（按 tick_server 调用次数计）。
const STATE_TTL: u32 = 200;

static MLG_ON: AtomicBool = AtomicBool::new(false);
static MLG_MIN_BITS: AtomicU64 = AtomicU64::new(0); // 0 表示还没同步，读默认

/// 每次服务端玩家 tick 自增（不依赖 `server_tick` 钩子是否派发）。
static CALLS: AtomicU32 = AtomicU32::new(0);

#[derive(Default, Clone)]
struct FallState {
    last_y: f64,
    init: bool,
    /// 从这一跳的最高点累计下来的下落距离（格）。
    fall: f64,
    /// 最近一次 tick_server 的全局序号，用来清理已经离线的玩家。
    seen: u32,
    /// 这个玩家自己的 tick 计数（与在线人数无关）。
    tick: u32,
    /// 上次检查自动装水时的 `tick`。
    last_refill: u32,
    /// 这一跳是否已经离开地面并查过背包里有没有水桶。
    air: bool,
    /// 这一跳开始时背包里有没有水桶（飞行途中一般不变，省得每 tick 读背包）。
    has_water: bool,
    /// 这一跳是否已经放过水（避免水桶用掉后还继续扫地面）。
    mlg_done: bool,
}

static STATES: LazyLock<Mutex<HashMap<u128, FallState>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Clone, Copy, Default)]
struct Keys {
    water_bucket: Option<ItemKey>,
    bucket: Option<ItemKey>,
    water_block: Option<BlockKey>,
    water: Option<BlockState>,
    air: Option<BlockState>,
}

static KEYS: LazyLock<Mutex<Option<Keys>>> = LazyLock::new(|| Mutex::new(None));

fn lock<T>(mutex: &'static Mutex<T>) -> std::sync::MutexGuard<'static, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub fn register(r: &mut dyn Registrar) {
    let _ = r.register_setting(
        SettingSpec::toggle("mlg", "落地水（自动放水+空桶装水）", false)
            .tooltip("生存模式：下落时预测会摔伤且背包里有水桶，就提前在落点上方放水保命；空桶在身上且附近有水源时自动装水。单人/自己开的服务器生效（服务端也要装本模组）。"),
    );
    let _ = r.register_setting(
        SettingSpec::range(
            "mlgmin",
            "落地水触发下落高度（格）",
            MLG_MIN_MIN,
            MLG_MIN_MAX,
            MLG_MIN_STEP,
            MLG_MIN_DEFAULT,
        )
        .tooltip("预计这一跳总下落超过这么多格才放水。默认 3 格，覆盖原版开始掉血的 3 格以上下落。"),
    );
}

/// 客户端每 tick 把已刷新的设置同步给服务端半用（纯内存原子量）。
pub fn sync_client() {
    let c = chest::cfg();
    MLG_ON.store(c.mlg, Ordering::Relaxed);
    MLG_MIN_BITS.store(c.mlgmin.to_bits(), Ordering::Relaxed);
}

fn mlg_min() -> f64 {
    let bits = MLG_MIN_BITS.load(Ordering::Relaxed);
    if bits == 0 {
        MLG_MIN_DEFAULT
    } else {
        f64::from_bits(bits).clamp(MLG_MIN_MIN, MLG_MIN_MAX)
    }
}

fn keys(host: &dyn ServerHost) -> Keys {
    let mut cache = lock(&KEYS);
    if cache.is_none() {
        let item = |id: &str| {
            Identifier::parse(id)
                .ok()
                .and_then(|ident| host.item_key(&ident))
        };
        let water = ["minecraft:water[level=0]", "minecraft:water"]
            .iter()
            .find_map(|name| host.block_state_id(name));
        let air = host.block_state_id("minecraft:air");
        *cache = Some(Keys {
            water_bucket: item("minecraft:water_bucket"),
            bucket: item("minecraft:bucket"),
            water_block: host.block_key("minecraft:water"),
            water,
            air,
        });
    }
    cache.as_ref().copied().unwrap_or_default()
}

fn replaceable(host: &dyn Host, state: BlockState) -> bool {
    backend_of(host)
        .and_then(|backend| backend.block_state_replaceable(state))
        .unwrap_or(false)
}

/// 从脚底往下找第一块能站的地面（最多 `MLG_SCAN` 格），返回地面方块坐标。
/// 碰到水 / 熔岩 / 超过范围都返回 None，避免在水面或空中乱放水。
fn mlg_ground(
    host: &dyn Host,
    level: mod_api::LevelRef,
    feet: [f64; 3],
    air: BlockState,
    keys: &Keys,
) -> Option<[i32; 3]> {
    let x = feet[0].floor() as i32;
    let z = feet[2].floor() as i32;
    let start = feet[1].floor() as i32 - 1;
    for d in 0..MLG_SCAN {
        let y = start - d;
        let pos = [x, y, z];
        let Some(state) = level.block_state(host, pos) else {
            return None;
        };
        if keys.water_block.is_some() && level.block(host, pos) == keys.water_block {
            return None;
        }
        if state == air || replaceable(host, state) {
            continue;
        }
        return Some(pos);
    }
    None
}

/// 把背包里第一个水桶换成空桶。
fn consume_water_bucket(
    host: &mut dyn ServerHost,
    player: PlayerRef,
    slot: u32,
    stack: &ItemStack,
    keys: &Keys,
) -> bool {
    let Some(bucket_key) = keys.bucket else {
        return false;
    };
    let replacement = if stack.count() > 1 {
        let mut rest = stack.clone();
        if rest.set_count(stack.count() - 1).is_err() {
            return false;
        }
        Some(rest)
    } else {
        ItemStack::new(bucket_key, 1)
    };
    player.set_inventory_slot(host, slot, replacement).is_ok()
}

fn find_slot(slots: &[(u32, ItemStack)], key: ItemKey) -> Option<(u32, ItemStack)> {
    slots
        .iter()
        .find(|(slot, stack)| *slot <= 40 && stack.item() == key)
        .map(|(slot, stack)| (*slot, stack.clone()))
}

/// 预测会摔伤就在落点上方放水。
/// `fall_so_far`：从最高点已经掉下来的距离；`dist`：脚下到地面的距离；
/// 两者相加就是这一跳预计的总下落高度。
fn try_mlg(
    host: &mut dyn ServerHost,
    player: PlayerRef,
    level: mod_api::LevelRef,
    feet: [f64; 3],
    keys: &Keys,
    fall_so_far: f64,
    min_fall: f64,
) -> bool {
    let (Some(water_bucket), Some(water), Some(air)) = (keys.water_bucket, keys.water, keys.air)
    else {
        return false;
    };
    let Some(ground) = mlg_ground(host, level, feet, air, keys) else {
        return false;
    };
    let gy = ground[1];
    let dist = (feet[1] - (f64::from(gy) + 1.0)).max(0.0);
    // 已经掉了这么远 + 离地还有这么高 = 落地时预计的总下落高度。
    if fall_so_far + dist < min_fall {
        return false;
    }
    // 原版水桶只能放在可替换方块的位置（空气、草等）。落点上方那一格就放水。
    let target = [ground[0], gy + 1, ground[2]];
    let Some(here) = level.block_state(host, target) else {
        return false;
    };
    if here != air && !replaceable(host, here) {
        return false;
    }
    // 只有确定要放水了才去读背包。
    let slots = player.inventory_slots(host).unwrap_or_default();
    let Some((slot, stack)) = find_slot(&slots, water_bucket) else {
        return false;
    };
    let flags = BlockUpdateFlags::NEIGHBORS | BlockUpdateFlags::CLIENTS;
    if !matches!(level.set_block(host, target, water, flags), Ok(true)) {
        return false;
    }
    if consume_water_bucket(host, player, slot, &stack, keys) {
        return true;
    }
    // 背包没换成（极少见）：把水收回，免得白放一桶水。
    let _ = level.set_block(host, target, here, flags);
    false
}

fn try_refill(
    host: &mut dyn ServerHost,
    player: PlayerRef,
    level: mod_api::LevelRef,
    feet: [f64; 3],
    slots: &[(u32, ItemStack)],
    keys: &Keys,
) -> bool {
    let (Some(bucket_key), Some(water_bucket), Some(water), Some(air)) =
        (keys.bucket, keys.water_bucket, keys.water, keys.air)
    else {
        return false;
    };
    // 已经有水桶就不必装；先找空桶。
    if slots
        .iter()
        .any(|(slot, stack)| *slot <= 40 && stack.item() == water_bucket)
    {
        return false;
    }
    let Some((slot, stack)) = find_slot(slots, bucket_key) else {
        return false;
    };
    let Some(water_stack) = ItemStack::new(water_bucket, 1) else {
        return false;
    };
    // 空桶能叠堆：多于一桶时，找背包里第一个空槽放新水桶，原槽减 1。
    let split = if stack.count() > 1 {
        let Some(empty) = (0..36u32).find(|s| !slots.iter().any(|(slot, _)| slot == s)) else {
            return false;
        };
        let mut rest = stack.clone();
        if rest.set_count(stack.count() - 1).is_err() {
            return false;
        }
        Some((empty, rest))
    } else {
        None
    };
    let cx = feet[0].floor() as i32;
    let cy = feet[1].floor() as i32;
    let cz = feet[2].floor() as i32;
    let mut best: Option<([i32; 3], i32)> = None;
    for dy in -2..=1 {
        for dx in -REFILL_RANGE..=REFILL_RANGE {
            for dz in -REFILL_RANGE..=REFILL_RANGE {
                let d2 = dx * dx + dy * dy + dz * dz;
                if d2 > REFILL_RANGE * REFILL_RANGE {
                    continue;
                }
                if let Some((_, bd)) = best {
                    if d2 >= bd {
                        continue;
                    }
                }
                let pos = [cx + dx, cy + dy, cz + dz];
                if level.block_state(host, pos) == Some(water) {
                    best = Some((pos, d2));
                }
            }
        }
    }
    let Some((pos, _)) = best else {
        return false;
    };
    let flags = BlockUpdateFlags::NEIGHBORS | BlockUpdateFlags::CLIENTS;
    if !matches!(level.set_block(host, pos, air, flags), Ok(true)) {
        return false;
    }
    let ok = match split {
        Some((empty, rest)) => {
            if player.set_inventory_slot(host, slot, Some(rest)).is_ok() {
                player
                    .set_inventory_slot(host, empty, Some(water_stack.clone()))
                    .is_ok()
            } else {
                false
            }
        }
        None => player
            .set_inventory_slot(host, slot, Some(water_stack.clone()))
            .is_ok(),
    };
    if !ok {
        // 背包写失败就把水放回去，避免白丢一桶。
        let _ = level.set_block(host, pos, water, flags);
        return false;
    }
    true
}

/// 服务端玩家 tick 前调用：更新下落状态，然后提前放水 / 自动装水。
pub fn tick_server(host: &mut dyn ServerHost, event: &mut PlayerTickPreEvent) {
    if !MLG_ON.load(Ordering::Relaxed) && !crate::server_options::enabled(crate::server_options::MLG) {
        return;
    }
    let player = event.player;
    let entity = player.entity();
    let Some(pos) = entity.position(host) else {
        return;
    };
    let Some(uuid) = entity.uuid(host) else {
        return;
    };
    let now = CALLS.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
    let creative = player.is_creative(host).unwrap_or(false)
        || player.is_spectator(host).unwrap_or(false);
    let on_ground = entity.on_ground(host).unwrap_or(false);
    let in_water = entity.is_in_water(host).unwrap_or(false);
    let flying = player
        .abilities(host)
        .map(|abilities| abilities.flying)
        .unwrap_or(false);
    let gliding = host
        .living(entity)
        .and_then(|living| living.is_gliding(host))
        .unwrap_or(false);
    let climbing = host
        .living(entity)
        .and_then(|living| living.is_climbing(host))
        .unwrap_or(false);
    let vy = entity.velocity(host).map(|v| v[1]).unwrap_or(0.0);

    let mut state = {
        let mut states = lock(&STATES);
        states.entry(uuid).or_default().clone()
    };
    state.tick = state.tick.wrapping_add(1);
    let ptick = state.tick;
    state.seen = now;

    let grounded_like = on_ground || in_water || flying || gliding || climbing || creative;
    if grounded_like {
        state.fall = 0.0;
        state.last_y = pos[1];
        state.init = true;
        state.air = false;
        state.has_water = false;
        state.mlg_done = false;
    } else if !state.init {
        state.last_y = pos[1];
        state.init = true;
    } else {
        let dy = pos[1] - state.last_y;
        if dy.abs() < 10.0 {
            if dy < 0.0 {
                state.fall += -dy;
            } else {
                state.fall = (state.fall - dy).max(0.0);
            }
        } else {
            // 瞬移 / 重生：不把这段距离算成下落。
            state.fall = 0.0;
        }
        state.last_y = pos[1];
    }

    let keys = keys(host);

    // 离开地面后的第一 tick 查一次背包有没有水桶：没有就整段下落都不必扫地面。
    if !grounded_like && !state.air {
        state.air = true;
        state.has_water = keys.water_bucket.is_some_and(|water_bucket| {
            player
                .inventory_slots(host)
                .unwrap_or_default()
                .iter()
                .any(|(slot, stack)| *slot <= 40 && stack.item() == water_bucket)
        });
    }

    // 只在真有可能触发时才去读维度/方块状态 —— 平常站在地上每 tick 只算几个读数。
    let mlg_candidate = !grounded_like
        && !state.mlg_done
        && state.has_water
        && vy < -0.2;
    let refill_due = !creative
        && ptick.wrapping_sub(state.last_refill) >= REFILL_EVERY
        && (on_ground || in_water || vy > -0.2);

    if mlg_candidate || refill_due {
        if let Some(level) = player.level(host) {
            if mlg_candidate && try_mlg(host, player, level, pos, &keys, state.fall, mlg_min()) {
                state.has_water = false;
                state.mlg_done = true;
            }
            if refill_due {
                state.last_refill = ptick;
                let slots = player.inventory_slots(host).unwrap_or_default();
                try_refill(host, player, level, pos, &slots, &keys);
            }
        }
    }

    let mut states = lock(&STATES);
    if states.len() >= 128 {
        // 在线人数多时 CALLS 走得快，TTL 按调用次数放宽，避免误删正在运行的状态。
        states.retain(|_, s| now.wrapping_sub(s.seen) <= STATE_TTL.saturating_mul(32));
    }
    states.insert(uuid, state);
}