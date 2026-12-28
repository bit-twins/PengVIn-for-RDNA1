use pengvin_shader::{HostGfx, ShaderOptions};

pub(super) fn matches(code: &[u8], opts: &ShaderOptions) -> bool {
    super::final_gather_gfx103::matches_abi(opts, HostGfx::Gfx10_1, 64)
        && super::final_gather_gfx103::matches_code(code)
}
