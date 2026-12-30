use pengvin_shader::{Addresses, Descriptors, HostGfx, ShaderOptions};

pub(super) fn matches(code: &[u8], opts: &ShaderOptions) -> bool {
    opts.target.gfx == HostGfx::Gfx10_1
        && opts.target.descriptors == Descriptors::Raw
        && opts.target.addresses == Addresses::Identity
        && super::temporal_resolve::matches(code, opts)
}
