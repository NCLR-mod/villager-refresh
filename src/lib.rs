//! 村民交易刷新（villager_refresh）
//!
//! 在村民交易界面交易列表右上方（标题与经验条左侧）加一个小方形「刷」字按钮。
//! 点击后：
//! 1. 服务端清掉该村民的交易列表，让它按当前职业和等级重新抽取；
//! 2. 立即自动重新打开同一个村民的交易界面，几乎无感，不会停留在关闭状态。
//!
//! 支持普通村民与流浪商人，单人、局域网和装有同版本模组的服务器均可用。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{LazyLock, Mutex};

use mod_api::*;

const ASK_CHANNEL: &str = "villager_refresh:ask";
const REPLY_CHANNEL: &str = "villager_refresh:reply";
const BUTTON_W: f32 = 16.0;
const BUTTON_H: f32 = 16.0;
const NO_ENTITY: u32 = u32::MAX;
const MAX_ATTEMPTS: u32 = 60;

static ASK_TOKEN: Mutex<Option<ToServer<String>>> = Mutex::new(None);
static REPLY_TOKEN: Mutex<Option<ToClient<String>>> = Mutex::new(None);

/// 点击后待发送给服务端的准星实体 id（u32::MAX 表示没有准星实体，让服务端找最近的商人）。
static PENDING_SEND: Mutex<Option<u32>> = Mutex::new(None);
/// 点击按钮时准星指的实体 id，用于判断重新打开时是否需要临时转视角对准村民。
static CLICK_TARGET_ID: AtomicU32 = AtomicU32::new(NO_ENTITY);

enum ReplyOutcome {
    Ok(u32),
    Err,
}

/// 回包在主线程不可用时暂存，交给 client_tick_post 处理。
static REPLY_ACTION: Mutex<Option<ReplyOutcome>> = Mutex::new(None);

#[derive(Clone, Copy)]
struct RefreshTask {
    uuid: u128,
    entity_id: Option<u32>,
    attempts: u32,
}

static TASKS: LazyLock<Mutex<HashMap<u128, RefreshTask>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// 按钮放在交易列表右上方、标题「交易」和右侧村民标题/经验条之间的空位。
fn button_rect(screen: &ScreenView<'_>) -> [f32; 4] {
    let [x, y, _, _] = screen.rect;
    [x + 108.0, y + 5.0, BUTTON_W, BUTTON_H]
}

fn inside(rect: [f32; 4], p: [f32; 2]) -> bool {
    p[0] >= rect[0] && p[0] < rect[0] + rect[2] && p[1] >= rect[1] && p[1] < rect[1] + rect[3]
}

/// 把本地相机转向实体中心，供原版「使用」键 / 潜行使用重新点开交易。
fn aim_at_entity(host: &mut dyn ClientHost, entity_id: u32) -> bool {
    let Some(player) = host.local_player() else {
        return false;
    };
    let Some(eye) = player.entity().eye_position(host) else {
        return false;
    };
    let Some(target) = host.entity(entity_id) else {
        return false;
    };
    let Some(pos) = target.position(host) else {
        return false;
    };
    let dx = pos[0] - eye[0];
    let dy = (pos[1] + 1.0) - eye[1];
    let dz = pos[2] - eye[2];
    let horiz = (dx * dx + dz * dz).sqrt();
    if horiz < 1e-4 && dy.abs() < 1e-4 {
        return false;
    }
    let yaw = (dz.atan2(dx).to_degrees() - 90.0) as f32;
    let pitch = (-dy.atan2(horiz).to_degrees()) as f32;
    host.set_local_rotation(yaw, pitch).is_ok()
}

#[derive(Default)]
struct VillagerRefresh;

#[mod_api::horizon_mod]
impl Hooks for VillagerRefresh {
    fn register(&self, r: &mut dyn Registrar, _cx: &RegistrationContext) {
        let ask = r
            .payload_handlers()
            .registrar("1")
            .optional()
            .play_to_server_typed::<String>(PayloadId(ASK_CHANNEL.to_owned()), handle_ask);
        let reply = r
            .payload_handlers()
            .registrar("1")
            .optional()
            .play_to_client_typed::<String>(PayloadId(REPLY_CHANNEL.to_owned()), handle_reply);
        *lock(&ASK_TOKEN) = Some(ask);
        *lock(&REPLY_TOKEN) = Some(reply);
    }

    fn screen_render_post(&self, _host: &dyn ClientHost, event: &mut ScreenRenderPostEvent<'_>) {
        if event.screen.menu != Some("minecraft:merchant") {
            return;
        }
        let rect = button_rect(event.screen);
        let hovered = inside(rect, event.screen.mouse);
        // 用原版按钮直接显示「刷」字，居中且随按钮悬停变色。
        let _ = event.draw.widget_button(rect, &Text::literal("刷"), true, hovered);
    }

    fn screen_mouse_button_pressed_pre(
        &self,
        host: &dyn ClientHost,
        event: &mut ScreenMouseButtonPressedPreEvent<'_>,
    ) -> Flow {
        if event.button != 0 || event.screen.menu != Some("minecraft:merchant") {
            return Flow::Continue;
        }
        let rect = button_rect(event.screen);
        if !inside(rect, event.screen.mouse) {
            return Flow::Continue;
        }
        let _ = host.play_local_sound(&SoundPlay::ui("minecraft:ui.button.click"), 0);
        let entity_id = match host.crosshair_target() {
            Some(CrosshairTarget::Entity { entity, .. }) => entity.id(),
            _ => NO_ENTITY,
        };
        CLICK_TARGET_ID.store(entity_id, Ordering::Relaxed);
        *lock(&PENDING_SEND) = Some(entity_id);
        Flow::Cancel
    }

    fn client_tick_post(&self, host: &mut dyn ClientHost, _event: &mut ClientTickPostEvent) {
        if let Some(entity_id) = lock(&PENDING_SEND).take() {
            // 先关掉旧界面，让服务端能清掉 Offers；随后回包到达会立刻重新打开。
            let _ = host.close_screen();
            if let Some(token) = lock(&ASK_TOKEN).clone() {
                let msg = if entity_id == NO_ENTITY {
                    String::new()
                } else {
                    entity_id.to_string()
                };
                let _ = token.send(host, &msg);
            } else {
                let _ = host.chat_line(Text::literal("村民交易刷新失败：刷新通道尚未就绪。"));
            }
        }

        if let Some(outcome) = lock(&REPLY_ACTION).take() {
            apply_reply(host, outcome);
        }
    }

    fn server_tick(&self, host: &mut dyn ServerHost, event: &mut ServerTickEvent<'_>) {
        let ServerTickPhase::ServerTickEnd {
            world_running: true,
        } = event.phase
        else {
            return;
        };
        let tasks: Vec<RefreshTask> = lock(&TASKS).values().copied().collect();
        for task in tasks {
            let Some(player) = host.player(task.uuid) else {
                lock(&TASKS).remove(&task.uuid);
                continue;
            };
            // 如果交易界面还没关掉，先替玩家关掉，下一 tick 再刷新。
            if let Some(menu) = player.container_menu(host) {
                if matches!(menu.kind(host), Some(Some(kind)) if kind == "minecraft:merchant") {
                    menu.close_container(host);
                    if task.attempts >= MAX_ATTEMPTS {
                        lock(&TASKS).remove(&task.uuid);
                        send_reply(host, player, "err");
                    } else if let Some(t) = lock(&TASKS).get_mut(&task.uuid) {
                        t.attempts += 1;
                    }
                    continue;
                }
            }

            if let Some(merchant_id) = try_refresh(host, player, task.entity_id) {
                let _ = player.action_bar(host, Text::literal("村民交易已刷新"));
                send_reply(host, player, &format!("ok:{merchant_id}"));
                lock(&TASKS).remove(&task.uuid);
            } else if task.attempts + 1 >= MAX_ATTEMPTS {
                send_reply(host, player, "err");
                lock(&TASKS).remove(&task.uuid);
            } else if let Some(t) = lock(&TASKS).get_mut(&task.uuid) {
                t.attempts += 1;
            }
        }
    }
}

fn apply_reply(host: &mut dyn ClientHost, outcome: ReplyOutcome) {
    match outcome {
        ReplyOutcome::Ok(merchant_id) => {
            // 点击按钮时准星没有对着这个商人（例如触屏），临时把镜头对准它再按使用键。
            if CLICK_TARGET_ID.load(Ordering::Relaxed) != merchant_id {
                let _ = aim_at_entity(host, merchant_id);
            }
            if host.playing() {
                let _ = host.click_mapping("key.use");
            } else {
                *lock(&REPLY_ACTION) = Some(ReplyOutcome::Ok(merchant_id));
            }
        }
        ReplyOutcome::Err => {
            let _ = host.chat_line(Text::literal("村民交易刷新失败：请靠近村民后再试。"));
        }
    }
}

fn handle_ask(msg: String, context: &mut dyn IPayloadContext) -> Result<(), String> {
    let player = context.player().map_err(|e| format!("no player: {e:?}"))?;
    let entity_id = if msg.is_empty() {
        None
    } else {
        msg.parse::<u32>().ok()
    };
    // 本 tick 内直接尝试刷新，成功就立刻回包，缩短界面关闭时间。
    // 若当前不在服务端主线程（拿不到 server_host），则交给 server_tick 排队处理。
    if let Ok(host) = context.server_host() {
        if let Some(merchant_id) = try_refresh(host, player, entity_id) {
            let _ = player.action_bar(host, Text::literal("村民交易已刷新"));
            send_reply(host, player, &format!("ok:{merchant_id}"));
            lock(&TASKS).remove(&player.uuid());
            return Ok(());
        }
    }
    lock(&TASKS).insert(
        player.uuid(),
        RefreshTask {
            uuid: player.uuid(),
            entity_id,
            attempts: 0,
        },
    );
    Ok(())
}

fn handle_reply(msg: String, context: &mut dyn IPayloadContext) -> Result<(), String> {
    let outcome = if let Some(rest) = msg.strip_prefix("ok:") {
        rest.parse::<u32>()
            .map(ReplyOutcome::Ok)
            .unwrap_or(ReplyOutcome::Err)
    } else {
        ReplyOutcome::Err
    };
    match context.client_host() {
        Ok(host) => apply_reply(host, outcome),
        Err(_) => *lock(&REPLY_ACTION) = Some(outcome),
    }
    Ok(())
}

fn send_reply(host: &mut dyn ServerHost, player: PlayerRef, msg: &str) {
    if let Some(token) = lock(&REPLY_TOKEN).clone() {
        let _ = token.send(host, player, &msg.to_owned());
    }
}

fn find_merchant(
    host: &mut dyn ServerHost,
    player: PlayerRef,
    entity_id: Option<u32>,
) -> Option<MerchantRef> {
    if let Some(id) = entity_id {
        if let Some(entity) = host.entity(id) {
            if let Some(merchant) = host.merchant(entity) {
                return Some(merchant);
            }
        }
    }
    // 回退：找玩家 8 格内最近的村民或流浪商人。
    let level = player.level(host)?;
    let pos = player.entity().position(host)?;
    let list = level.entities_in(
        host,
        [pos[0] - 8.0, pos[1] - 8.0, pos[2] - 8.0],
        [pos[0] + 8.0, pos[1] + 8.0, pos[2] + 8.0],
    )?;
    let mut best: Option<(f64, MerchantRef)> = None;
    for entity in list {
        let Some(merchant) = host.merchant(entity) else {
            continue;
        };
        let Some(p) = entity.position(host) else {
            continue;
        };
        let dx = p[0] - pos[0];
        let dy = p[1] - pos[1];
        let dz = p[2] - pos[2];
        let d = dx * dx + dy * dy + dz * dz;
        if best.is_none_or(|(bd, _)| d < bd) {
            best = Some((d, merchant));
        }
    }
    best.map(|(_, m)| m)
}

fn offers_cleared(host: &mut dyn ServerHost, merchant: MerchantRef) -> bool {
    merchant
        .offers(host)
        .is_some_and(|offers| offers.is_empty())
}

/// 清掉商人旧交易，返回商人的实体 id。
fn try_refresh(
    host: &mut dyn ServerHost,
    player: PlayerRef,
    entity_id: Option<u32>,
) -> Option<u32> {
    let merchant = find_merchant(host, player, entity_id)?;
    let merchant_id = merchant.entity().id();

    // 首选：直接删除实体 NBT 里的 Offers，保留职业、等级和声望，下次打开按原版规则重抽。
    let entity = merchant.entity();
    let removed = entity.run_command(
        host,
        "data remove entity @s Offers",
        PermissionLevel::Gamemasters,
    );
    if offers_cleared(host, merchant) {
        return Some(merchant_id);
    }
    if removed {
        // 命令执行了但界面还没完全关掉的极端情况，交给下一 tick 重试。
        return None;
    }

    // 回退：切换一次职业再切回来，原版会因此忘掉旧交易，下次打开重新抽取。
    if let Some(profession) = merchant.profession(host) {
        let alt = if profession == "minecraft:farmer" {
            "minecraft:librarian"
        } else {
            "minecraft:farmer"
        };
        if merchant.set_profession(host, alt) {
            if merchant.set_profession(host, &profession) {
                if offers_cleared(host, merchant) {
                    return Some(merchant_id);
                }
            } else {
                // 尽量恢复原职业。
                let _ = merchant.set_profession(host, &profession);
            }
        }
    }
    None
}