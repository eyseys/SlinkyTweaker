use super::arrow::{self, wrap_degrees, Arrow};
use super::{RENDER_ARROW, SEARCH_RANGE, VOID_FINDER, RUNTIME};
use crate::slinky::mem::{read_flag, read_u32, write_memory};
use crate::slinky::game::{Binding, Game};
use crate::slinky::mem::read_memory;
use crate::Result;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

const RANDOM: u32 = 2;
const MIN_PUSH: f32 = 45.0;
const MAX_SEARCH_ANGLE: f32 = 180.0;

static CANCELLED_BEFORE: AtomicU8 = AtomicU8::new(0);
static NUDGE: AtomicBool = AtomicBool::new(false);
static SELECTED_DIRECTION: AtomicU8 = AtomicU8::new(RANDOM as u8);
static DIRECTION_OVERRIDE: AtomicBool = AtomicBool::new(false);
static ARROW: Mutex<Option<Arrow>> = Mutex::new(None);
static VOID_ARROW: Mutex<Option<Arrow>> = Mutex::new(None);

fn now() -> f64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64()
}

fn enabled() -> bool {
    RUNTIME.get().is_some_and(|r| read_flag(r.native.enabled))
}
pub(super) unsafe extern "system" fn before_click(event: *mut c_void) {
    if let Some(r) = RUNTIME.get() {
        if read_u32(r.native.direction) == Some(r.native.void_direction) {
            let selected = SELECTED_DIRECTION.load(Ordering::Acquire) as u32;
            let selected = if selected < r.native.direction_count { selected } else { RANDOM };
            if write_memory(r.native.direction, &selected.to_le_bytes()) {
                DIRECTION_OVERRIDE.store(true, Ordering::Release);
            }
        }
    }
    if let Some(flags) = (!event.is_null()).then(|| read_memory(event as usize + 0x10, 2)).flatten() {
        CANCELLED_BEFORE.store(flags[1], Ordering::Release);
    }
}

pub(super) unsafe extern "system" fn after_click(event: *mut c_void) {
    if DIRECTION_OVERRIDE.swap(false, Ordering::AcqRel) {
        if let Some(r) = RUNTIME.get() {
            let _ = write_memory(r.native.direction, &r.native.void_direction.to_le_bytes());
        }
    }
    if event.is_null() {
        return;
    }
    if let Some(flags) = read_memory(event as usize + 0x10, 2) {
        if enabled() && flags[0] == 1 && flags[1] == 1 && CANCELLED_BEFORE.load(Ordering::Acquire) == 0 {
            NUDGE.store(true, Ordering::Release);
        }
    }
}

pub(super) unsafe extern "system" fn tick(ctx: *mut c_void) {
    let Some(r) = RUNTIME.get() else { return };
    let nudge = NUDGE.swap(false, Ordering::AcqRel);
    if ctx.is_null() || !enabled() {
        clear_arrow();
        return;
    }
    let render_arrow = r.settings[RENDER_ARROW].flag();
    let void_finder = r.settings[VOID_FINDER].flag();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        r.natives.frame(ctx, |g| {
            let target = if render_arrow || void_finder { aim(g)? } else { None };
            let void_target = if void_finder {
                match target {
                    Some((mut predicted, yaw)) => {
                        let radians = (yaw as f64).to_radians();
                        let forward_x = -radians.sin();
                        let forward_z = radians.cos();
                        let mut marker = None;
                        // Mark the first void point within the configured search range.
                        let range = r.settings[SEARCH_RANGE].number(30.0).clamp(0.0, 30.0) as f64;
                        for step in 1..=(range.ceil() as usize) {
                            let distance = step as f64;
                            predicted.position[0] = predicted.position[0]
                                + forward_x * distance;
                            predicted.position[2] = predicted.position[2]
                                + forward_z * distance;
                            if !g.has_ground_below(
                                predicted.position[0],
                                predicted.position[1],
                                predicted.position[2],
                            )? {
                                predicted.prev_position = predicted.position;
                                marker = Some((predicted, yaw));
                                break;
                            }
                            predicted.position[0] -= forward_x * distance;
                            predicted.position[2] -= forward_z * distance;
                        }
                        marker
                    }
                    None => None,
                }
            } else {
                None
            };
            Ok((if render_arrow { target } else { None }, void_target))
        })
    }));
    let (aim, void_aim) = match result {
        Ok(Ok(Some(pair))) => pair,
        _ => (None, None),
    };
    ARROW
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(Arrow::default)
        .update(aim, nudge, now());
    VOID_ARROW
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(Arrow::default)
        .update(void_aim, false, now());
}

fn aim(g: &Game) -> Result<Option<(arrow::Target, f32)>> {
    let Some(r) = RUNTIME.get() else { return Ok(None) };
    if !g.key_pressed(g.key(Binding::Attack)?)? {
        return Ok(None);
    }
    let mode = read_u32(r.native.direction).unwrap_or(RANDOM);
    let Some(target_entity) = g.crosshair_player()? else {
        return Ok(None);
    };
    if g.tagged(target_entity)? || !conditions_met(g)? {
        return Ok(None);
    }
    let bounds = g.bounds(target_entity)?;
    let target = arrow::Target {
        id: g.entity_id(target_entity)?,
        position: g.position(target_entity)?,
        prev_position: g.previous_position(target_entity)?,
        half_width: (bounds.max[0] - bounds.min[0]) * 0.5,
    };
    let base_yaw = g.angles()?.yaw;
    if mode == r.native.void_direction {
        let range = r.settings[SEARCH_RANGE].number(30.0).clamp(0.0, 30.0) as f64;
        if range <= 0.0 {
            SELECTED_DIRECTION.store(RANDOM as u8, Ordering::Release);
            return Ok(None);
        }
        // Compare every native direction (left/right/strafe/automatic, excluding
        // random) and choose the one whose predicted knockback reaches a void soonest.
        let mut chosen: Option<(u32, f32, f64)> = None;
        for direction in 0..r.native.direction_count {
            if direction == RANDOM {
                continue;
            }
            if !write_memory(r.native.direction, &direction.to_le_bytes()) {
                continue;
            }
            let push_result = g.displace_yaw(target_entity);
            let _ = write_memory(r.native.direction, &r.native.void_direction.to_le_bytes());
            let push = push_result?;
            if push.abs() < MIN_PUSH {
                continue;
            }
            let yaw = wrap_degrees(base_yaw + push);
            let angle = wrap_degrees(yaw - base_yaw).abs();
            if angle > MAX_SEARCH_ANGLE {
                continue;
            }
            if let Some(distance) = reaches_void(g, target, yaw, range)? {
                if chosen.is_none_or(|(_, _, best_distance)| distance < best_distance) {
                    chosen = Some((direction, yaw, distance));
                }
            }
        }
        if let Some((direction, yaw, _)) = chosen {
            SELECTED_DIRECTION.store(direction as u8, Ordering::Release);
            Ok(Some((target, yaw)))
        } else {
            SELECTED_DIRECTION.store(RANDOM as u8, Ordering::Release);
            Ok(None)
        }
    } else {
        if mode == RANDOM {
            return Ok(None);
        }
        let push = g.displace_yaw(target_entity)?;
        if push.abs() < MIN_PUSH {
            return Ok(None);
        }
        Ok(Some((target, wrap_degrees(base_yaw + push))))
    }
}

fn reaches_void(g: &Game, target: arrow::Target, yaw: f32, range: f64) -> Result<Option<f64>> {
    let radians = (yaw as f64).to_radians();
    let forward_x = -radians.sin();
    let forward_z = radians.cos();
    let samples = (range * 2.0).ceil() as usize;
    for step in 1..=samples {
        let distance = step as f64 * 0.5;
        let x = target.position[0] + forward_x * distance;
        let z = target.position[2] + forward_z * distance;
        if !g.has_ground_below(x, target.position[1], z)? {
            return Ok(Some(distance));
        }
    }
    Ok(None)
}

fn clear_arrow() {
    *ARROW.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *VOID_ARROW.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

fn conditions_met(g: &Game) -> Result<bool> {
    let Some(r) = RUNTIME.get() else { return Ok(false) };
    let (weapon, knockback) = g.holding_weapon()?;
    if read_flag(r.native.require_weapon) && !weapon {
        return Ok(false);
    }
    Ok(knockback || (!read_flag(r.native.require_kb_enchant) && g.sprinting()?))
}

pub(super) unsafe extern "system" fn render(event: *mut c_void) {
    let Some(r) = RUNTIME.get() else { return };
    let render_arrow = r.settings[RENDER_ARROW].flag();
    let void_finder = r.settings[VOID_FINDER].flag();
    if event.is_null() || !enabled() || (!render_arrow && !void_finder) {
        return;
    }
    let Some(bytes) = read_memory(event as usize + 8, 28) else {
        return;
    };
    let origin: [f64; 3] = std::array::from_fn(|i| f64::from_le_bytes(bytes[i * 8..][..8].try_into().unwrap()));
    if !origin.iter().all(|v| v.is_finite()) {
        return;
    }
    let partial = f32::from_le_bytes(bytes[24..28].try_into().unwrap());
    let partial = if (0.0..=1.0).contains(&partial) { partial } else { 1.0 };
    let time = now();
    let accent = crate::slinky::accent_color();
    if render_arrow {
        if let Some(arrow) = ARROW.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            unsafe { arrow.render(origin, partial, accent, time) };
        }
    }
    if void_finder {
        if let Some(marker) = VOID_ARROW.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            unsafe { marker.render(origin, partial, [1.0, 0.15, 0.15], time) };
        }
    }
}
