//! 坚守者黑暗的两半 —— 0.3.0 版：渲染钩子里不再调用任何宿主方法。
//!
//! 0.2.0 在 `render_fog` 里查了相机实体、LivingRef 和效果表，而这个钩子是在
//! **渲染过程中**每帧触发的：宿主要在那一帧借用世界/实体时，再反过来被 mod
//! 调用一次，属于最危险的时机。0.3.0 把这里改成纯算术：
//!
//! - 黑暗的雾在数据上就是"环境雾被压到 15 格"，我们只看 `FogData` 自己的数字：
//!   `environmental_end` 明显小于渲染距离（≤ 24 且不到渲染距离的一半）时，
//!   认为这是被短雾压住了，把它推回渲染距离。不再需要知道玩家身上有没有效果。
//! - 开关 `fog` 由 tick 钩子（那里读设置是安全的）缓存到静态里，渲染钩子只读缓存。
//!
//! 代价：失明、水下那类把雾压得很短的场景也会被推远 —— 都是"看得更远"，不碰世界数据。
//!
//! 服务端只有启用去黑雾时才会：`mob_effect_applicable` 在效果落地之前答 `Deny`，黑暗根本进不了
//! 玩家身上（只在自建世界 / 自建服务器上生效），这个钩子只在有效果落地时触发，不在进世界时跑。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};

use mod_api::{
    ClientHost, EffectApplicable, EffectKey, FogType, MobEffectApplicableEvent, Registrar,
    RenderFogEvent, ServerHost, SettingSpec,
};

static DARKNESS: LazyLock<Mutex<Option<EffectKey>>> = LazyLock::new(|| Mutex::new(None));
/// `fog` 设置的缓存：渲染钩子只读它，不碰宿主。
static FOG_ON: AtomicBool = AtomicBool::new(false);

fn key() -> Option<EffectKey> {
    *DARKNESS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub fn register(r: &mut dyn Registrar) {
    let key = r.effect_key("minecraft:darkness");
    *DARKNESS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(key);
    let _ = r.register_setting(
        SettingSpec::toggle("fog", "清掉坚守者黑雾", false)
            .tooltip("默认关闭；关掉时保留原版黑暗效果与视野雾。"),
    );
}

/// 由 `client_tick_post` 每 20 tick 调一次：把设置读出来存进静态（tick 里读宿主是安全的）。
pub fn sync(host: &mut dyn ClientHost) {
    FOG_ON.store(host.setting_bool("fog").unwrap_or(false), Ordering::Relaxed);
}

pub fn fog_on() -> bool {
    FOG_ON.load(Ordering::Relaxed)
}

/// 客户端：只改 `FogData` 的数字，不调用任何宿主方法。
pub fn clear(_host: &dyn ClientHost, event: &mut RenderFogEvent<'_>) {
    if !fog_on() {
        return;
    }
    if event.fog_type != FogType::Atmospheric {
        return;
    }
    let fog = &mut *event.fog;
    let render = fog.render_distance_end;
    let end = fog.environmental_end;
    if !render.is_finite() || !end.is_finite() || render < 32.0 {
        return;
    }
    // 只处理"被压得很短"的雾：15 格（黑暗/失明）这一类。
    if end > 24.0 || end >= render * 0.5 {
        return;
    }
    fog.environmental_start = render * 0.75;
    fog.environmental_end = render;
    fog.sky_end = render;
    fog.cloud_end = render;
}

/// 服务端（自己的世界 / 自己的服务器）：黑暗不许落地。
pub fn applicable(
    _host: &mut dyn ServerHost,
    event: &mut MobEffectApplicableEvent,
) -> Option<EffectApplicable> {
    if !fog_on() && !crate::server_options::enabled(crate::server_options::FOG) {
        return None;
    }
    let darkness = key()?;
    (event.effect == darkness).then_some(EffectApplicable::Deny)
}
