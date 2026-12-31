//! Easy_PVE（原 NCLR 明视）：去黑暗 + 箱子/矿石描边 + 玩家雷达 + 敌对生物辅助。
//!
//! 三件事都只改“看得见什么”，不碰世界数据：
//!
//! 1. **去黑暗**。原版 `minecraft:darkness` 会做三件事：把光照图整体压暗
//!    （`sculk.rs::darkness_lighting`，受选项 `darknessEffectScale` 缩放）、
//!    把视野距离雾收到 15 格（`fog.rs`，不受该选项影响）、以及那层脉动。
//!    - 客户端：`render_fog` 钩子把被收短的雾距推回渲染距离 —— 联机也生效。
//!    - 服务端：`server_tick` 里把玩家身上的 `darkness` 直接摘掉 —— 只在
//!      自己开的世界 / 自己装的服务器上跑得到，那边就是彻底没有这个效果。
//! 2. **箱子/矿石描边**：客户端每 tick 扫一小片方块，记住身边容器与矿石的位置，
//!    在 `submit_custom_geometry` 里按种类上色，用 `WorldDepth::ThroughWalls`
//!    画一圈 12 条细线 —— 穿墙可见。
//! 3. **玩家雷达**（0.4.0）：把已经同步到本机的其他玩家同样框出来，左上角列
//!    名字 + 距离 + 方位。句柄来自 `entity_entering_section`，位置每 tick 读一次。
//!
//! 掉落物那种“客户端读不到”的问题这里不存在：方块状态是服务端同步下来、
//! 客户端自己持有的，`level_block` 在客户端直接可读。
//!
//! 0.9.0：小地图整块移除（源码留档在 work\retired\sight-map-0.8.1.rs），
//! 同时删掉地图专用的手指钩子，以及 map / mrange / mtap / follow / cave / chunk 六个开关。

mod auto;
mod chest;
mod coords;
mod flight;
mod fog;
mod drops;
mod hostile;
mod menu;
mod players;
mod qol;
mod speed;
mod server_options;
mod world;

use std::sync::atomic::{AtomicU64, Ordering};

use mod_api::{
    ClientAttackTargetEvent, ClientHost, ClientPacketEvent, ClientTickPostEvent, EffectApplicable,
    ScreenMouseButtonReleasedPreEvent, ScreenMouseDraggedPreEvent,
    EntityEnteringSectionEvent, EntityOutlineEvent, EntitySizeEvent, Flow, GuiRenderPostEvent, Host,
    Hooks, HostSide, MobEffectApplicableEvent, MouseButtonPreEvent, PlayerTickPreEvent, Registrar,
    RegistrationContext, ScreenMouseButtonPressedPreEvent, ScreenMouseScrolledPreEvent,
    ScreenRenderPostEvent, ServerHost, ServerTickEvent, SubmitCustomGeometryEvent, TouchInputEvent,
};

#[derive(Default)]
struct EasyPve;

/// 0.11.6：最近一次真正跑过客户端 tick 的宿主毫秒时钟。
/// 用来发现 `client_tick_post` 没被宿主派发（或这一钩子被引擎跳过）的情况，
/// 好让 `player_tick_pre` 那条每 tick 都会来的路兜底。
static LAST_CLIENT_TICK: AtomicU64 = AtomicU64::new(0);
/// client_tick_post 超过这么久没来就由 player_tick_pre 补跑一次客户端 tick。
const FALLBACK_GAP_MS: u64 = 400;

/// 所有跟"每客户端 tick 刷新一次"有关的事：面板、扫描、玩家/敌对/群系/雾。
fn client_tick_body(host: &mut dyn ClientHost) {
    LAST_CLIENT_TICK.store(host.millis(), Ordering::Relaxed);
    menu::tick(host);
    let was_in_world = chest::ticks() > 0;
    chest::scan(host);
    qol::sync_client();
    let in_world = chest::ticks() > 0;
    if in_world || was_in_world {
        // 刚离开世界的那一 tick 也跑一次：让玩家/敌对表自己收尾（松开按住的右键等）。
        players::tick(host);
        drops::tick(host);
        hostile::tick(host);
        world::tick(host);
        coords::tick(host);
        speed::tick(host);
        fog::sync(host);
    }
}

#[mod_api::horizon_mod]
impl Hooks for EasyPve {
    fn register(&self, r: &mut dyn Registrar, _cx: &RegistrationContext) {
        fog::register(r);
        chest::register(r);
        players::register(r);
        drops::register(r);
        hostile::register(r);
        world::register(r);
        coords::register(r);
        flight::register(r);
        qol::register(r);
        speed::register(r);
        auto::register(r);
    }

    fn client_tick_post(&self, host: &mut dyn ClientHost, _event: &mut ClientTickPostEvent) {
        // 所有读宿主的活都在 tick 里做完（设置、方块、玩家位置），
        // 渲染钩子 render_fog / submit_custom_geometry 只读静态缓存。
        client_tick_body(host);
    }

    /// 0.12.6：服务端每 10 tick 把全服在线玩家坐标广播给所有在线玩家
    /// （通过可选的原版自定义载荷通道 easy_pve:coords）。
    fn server_tick(&self, host: &mut dyn ServerHost, event: &mut ServerTickEvent<'_>) {
        server_options::refresh(host);
        let cfg = chest::cfg();
        if cfg.coords || server_options::enabled(server_options::COORDS) {
            coords::server_tick(host, event);
        }
        if cfg.dropnames || cfg.drophl || server_options::enabled(server_options::DROPS) {
            drops::server_tick(host, event);
        }
    }

    /// 0.12.6：客户端在处理的每个服务端 play 包里找 easy_pve:coords，收下远处玩家坐标快照。
    fn client_packet(&self, host: &mut dyn ClientHost, event: &mut ClientPacketEvent<'_>) {
        coords::client_packet(host, event);
        drops::client_packet(host, event);
    }

    /// 客户端每写一次实体位置、跨过 16³ 区段就通知一次：借这个拿玩家句柄。
    fn entity_entering_section(&self, host: HostSide<'_>, event: &mut EntityEnteringSectionEvent) {
        // HostSide 不实现 Copy：先给 hostile 用，最后才交给 players 消费。
        hostile::entered(&host, event);
        players::entered(host, event);
    }

    /// 创造式飞行：服务端给能力 / 客户端预测，两条路各走各的。
    fn player_tick_pre(&self, host: HostSide<'_>, event: &mut PlayerTickPreEvent) {
        match host {
            HostSide::Server(h) => {
                flight::tick_server(h, event);
                qol::tick_server(h, event);
            }
            HostSide::Client(h) => {
                flight::tick_client(h, event);
                auto::tick_client(h, event);
                // 0.11.6 兜底：client_tick_post 要是没被宿主派发（或者一直超时被跳过），
                // 就用每 tick 必来的 player_tick_pre 补跑客户端 tick，画面标记和战斗辅助
                // 不再跟着一起哑火。正常派发时 LAST_CLIENT_TICK 每 tick 都在刷新，这里不会触发。
                let now = h.millis();
                let last = LAST_CLIENT_TICK.load(Ordering::Relaxed);
                if now.saturating_sub(last) > FALLBACK_GAP_MS {
                    client_tick_body(h);
                }
            }
        }
    }

    fn entity_size(&self, host: &dyn Host, event: &mut EntitySizeEvent<'_>) {
        hostile::sized(host, event);
    }

    fn entity_outline(&self, host: &dyn ClientHost, event: &mut EntityOutlineEvent<'_>) {
        hostile::outline(host, event);
        drops::outline(event);
    }

    fn client_attack_target(
        &self,
        host: &mut dyn ClientHost,
        event: &mut ClientAttackTargetEvent<'_>,
    ) -> Flow {
        hostile::attack_target(host, event)
    }

    fn gui_render_post(&self, host: &dyn ClientHost, event: &mut GuiRenderPostEvent<'_>) {
        // 别的模组开着整屏界面（比如小地图那张全屏地图）时整层让位：
        // host.mod_screen() 非 None 就说明有一张 mod 屏幕盖在世界上。
        if host.mod_screen().is_some() {
            return;
        }
        players::hud(host, event);
        drops::hud(host, event);
        hostile::hud(host, event);
        world::hud(host, event);
        coords::hud(host, event);
        speed::hud(host, event);
        menu::button(host, event);
    }

    /// 触屏：右上角「参数」按钮吃掉落在自己身上的那一下。
    fn touch_input(&self, host: &mut dyn ClientHost, event: &mut TouchInputEvent) -> Flow {
        menu::touch(host, event)
    }

    /// 鼠标：桌面端同一颗按钮。
    fn mouse_button_pre(
        &self,
        host: &mut dyn ClientHost,
        event: &mut MouseButtonPreEvent,
    ) -> Flow {
        menu::mouse(host, event)
    }

    /// 模组自己的屏幕（`mod_screen_open` 开的）：参数面板由它自己画。
    fn screen_render_post(&self, host: &dyn ClientHost, event: &mut ScreenRenderPostEvent<'_>) {
        menu::screen_render(host, event);
    }

    fn screen_mouse_button_pressed_pre(
        &self,
        host: &dyn ClientHost,
        event: &mut ScreenMouseButtonPressedPreEvent<'_>,
    ) -> Flow {
        menu::screen_press(host, event)
    }

    fn screen_mouse_scrolled_pre(
        &self,
        host: &dyn ClientHost,
        event: &mut ScreenMouseScrolledPreEvent<'_>,
    ) -> Flow {
        menu::screen_scroll(host, event)
    }

    /// 0.12.5：原版滑块拖动 / 抬手。
    fn screen_mouse_dragged_pre(
        &self,
        host: &dyn ClientHost,
        event: &mut ScreenMouseDraggedPreEvent<'_>,
    ) -> Flow {
        menu::screen_drag(host, event)
    }

    fn screen_mouse_button_released_pre(
        &self,
        host: &dyn ClientHost,
        event: &mut ScreenMouseButtonReleasedPreEvent<'_>,
    ) -> Flow {
        menu::screen_release(host, event)
    }

    fn submit_custom_geometry(
        &self,
        host: &dyn ClientHost,
        event: &mut SubmitCustomGeometryEvent<'_>,
    ) {
        chest::draw(host, event);
        hostile::draw(host, event);
        players::draw(host, event);
    }

    fn render_fog(&self, host: &dyn ClientHost, event: &mut mod_api::RenderFogEvent<'_>) {
        fog::clear(host, event);
    }

    fn mob_effect_applicable(
        &self,
        host: &mut dyn ServerHost,
        event: &mut MobEffectApplicableEvent,
    ) -> Option<EffectApplicable> {
        fog::applicable(host, event)
    }
}

