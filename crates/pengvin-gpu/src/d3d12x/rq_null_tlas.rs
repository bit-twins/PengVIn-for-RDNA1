
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};

const COUNTER: u64 = (1 << 37) - (20 << 20);
const BYTES: usize = 4096;
const _: () = assert!(COUNTER + BYTES as u64 <= (1 << 37) - (16 << 20));

/// The word of `host_rt::parts` switches, in the counter's page.
const PARTS_OFF: u64 = COUNTER + 64;

/// Mask switching off all three ray-tracing parts when `load_ray_tracing = false` on `Structures`
/// (which builds an empty 0-instance TLAS in that mode). `Lowered` never forces this mask: it
/// preserves the requested parts so indoor Lighting/Reflections keep working without ray tracing
/// loaded.
const ALL_PARTS_OFF: u32 = crate::host_rt::parts::Part::Reflections.bit()
    | crate::host_rt::parts::Part::Lighting.bit()
    | crate::host_rt::parts::Part::Shadows.bit();

fn supports_part_switch(target: &pengvin_shader::Target) -> bool {
    matches!(
        target.ray_nodes,
        pengvin_shader::RayNodes::Structures | pengvin_shader::RayNodes::Lowered
    )
}

pub(crate) fn counter(target: &pengvin_shader::Target) -> Option<u64> {
    (target.ray_nodes == pengvin_shader::RayNodes::Structures).then_some(COUNTER)
}

/// The switch a ray-query program reads: the parts word and its part's bit.
pub(crate) fn part_switch(target: &pengvin_shader::Target, program: u32) -> Option<(u64, u32)> {
    if !supports_part_switch(target) {
        return None;
    }
    crate::host_rt::parts::part_of(program).map(|part| (PARTS_OFF, part.bit()))
}

fn effective_parts_off(
    ray_nodes: pengvin_shader::RayNodes,
    loaded: bool,
    parts_mask: u32,
) -> u32 {
    if ray_nodes == pengvin_shader::RayNodes::Structures && !loaded {
        ALL_PARTS_OFF
    } else {
        parts_mask
    }
}

pub(crate) fn write_parts_off(mask: u32) {
    if READY.get() == Some(&true) {
        unsafe { (*(PARTS_OFF as *const AtomicU32)).store(mask, Ordering::Release) };
    }
}

pub(crate) fn sync_parts_off() {
    let ray_nodes = super::backend::shader_target().ray_nodes;
    let mask = effective_parts_off(
        ray_nodes,
        crate::host_rt::ray_tracing_loaded(),
        crate::host_rt::parts::parts_off(),
    );
    write_parts_off(mask);
}

static READY: OnceLock<bool> = OnceLock::new();
static REPORTED: AtomicU32 = AtomicU32::new(0);

pub(crate) fn start() {
    if !supports_part_switch(&super::backend::shader_target()) {
        return;
    }
    READY.get_or_init(|| {
        let made = crate::um::own_at(COUNTER as usize, BYTES).is_some();
        if !made {
            panic!("the ray-query null-TLAS counter at {COUNTER:#x} cannot be made");
        }
        unsafe { std::ptr::write_bytes(COUNTER as *mut u8, 0, BYTES) };
        true
    });
    sync_parts_off();
}

fn take_new(current: u32, reported: &AtomicU32) -> Option<u32> {
    let prev = reported.load(Ordering::Relaxed);
    if current > prev {
        reported.store(current, Ordering::Relaxed);
        Some(current)
    } else {
        None
    }
}

pub(crate) fn report() {
    if READY.get() != Some(&true) {
        return;
    }
    let current = unsafe { (*(COUNTER as *const AtomicU32)).load(Ordering::Acquire) };
    if let Some(total) = take_new(current, &REPORTED) {
        tracing::error!(
            lanes = total,
            "ray query traced against a null or out-of-range TLAS"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_rt::parts::Part;

    #[test]
    fn lowered_preserves_parts_and_structures_keeps_empty_tlas_semantics() {
        let shadows = Part::Shadows.bit();
        let refl_only = Part::Lighting.bit() | Part::Shadows.bit();
        // load_ray_tracing = false: Lowered preserves the exact parts_mask so Off (= Shadows only)
        // keeps Reflections & Lighting working on indoor geometry with zero bright-sky leak.
        assert_eq!(
            effective_parts_off(pengvin_shader::RayNodes::Lowered, false, 0),
            0
        );
        assert_eq!(
            effective_parts_off(pengvin_shader::RayNodes::Lowered, false, shadows),
            shadows
        );
        assert_eq!(
            effective_parts_off(pengvin_shader::RayNodes::Lowered, false, refl_only),
            refl_only
        );
        assert_eq!(
            effective_parts_off(pengvin_shader::RayNodes::Lowered, false, ALL_PARTS_OFF),
            ALL_PARTS_OFF
        );
        // load_ray_tracing = true: Lowered also preserves the exact parts_mask.
        assert_eq!(
            effective_parts_off(pengvin_shader::RayNodes::Lowered, true, 0),
            0
        );
        assert_eq!(
            effective_parts_off(pengvin_shader::RayNodes::Lowered, true, shadows),
            shadows
        );
        assert_eq!(
            effective_parts_off(pengvin_shader::RayNodes::Lowered, true, refl_only),
            refl_only
        );
        assert_eq!(
            effective_parts_off(pengvin_shader::RayNodes::Lowered, true, ALL_PARTS_OFF),
            ALL_PARTS_OFF
        );
        // Structures with load_ray_tracing = false carries empty-TLAS semantics: all parts off.
        assert_eq!(
            effective_parts_off(pengvin_shader::RayNodes::Structures, false, shadows),
            ALL_PARTS_OFF
        );
        assert_eq!(
            effective_parts_off(pengvin_shader::RayNodes::Structures, false, 0),
            ALL_PARTS_OFF
        );
        // Structures with rays loaded keeps the caller's mask unchanged.
        assert_eq!(
            effective_parts_off(pengvin_shader::RayNodes::Structures, true, 0),
            0
        );
        assert_eq!(
            effective_parts_off(pengvin_shader::RayNodes::Structures, true, refl_only),
            refl_only
        );
    }

    #[test]
    fn part_switch_enables_for_lowered_while_counter_stays_structures_only() {
        let mut lowered = pengvin_shader::Target::default();
        lowered.ray_nodes = pengvin_shader::RayNodes::Lowered;
        assert_eq!(counter(&lowered), None);
        assert_eq!(
            part_switch(&lowered, 0xf5ac780e),
            Some((PARTS_OFF, Part::Reflections.bit()))
        );
        assert_eq!(
            part_switch(&lowered, 0x7092fb0d),
            Some((PARTS_OFF, Part::Lighting.bit()))
        );
        assert_eq!(part_switch(&lowered, 0xdeadbeef), None);

        let mut structures = pengvin_shader::Target::default();
        structures.ray_nodes = pengvin_shader::RayNodes::Structures;
        assert_eq!(counter(&structures), Some(COUNTER));
        assert_eq!(
            part_switch(&structures, 0xf5ac780e),
            Some((PARTS_OFF, Part::Reflections.bit()))
        );
    }
}
