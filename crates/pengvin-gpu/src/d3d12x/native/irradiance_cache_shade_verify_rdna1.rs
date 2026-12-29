use pengvin_shader::ShaderOptions;

// Upstream 0.3.3 folded `irradiance_cache_shade_verify_gfx103` into
// `compute::SHADE_VERIFY` (same bytes/digest/ABI); the Rdna1 arch gate lives
// in the registry entry.
pub(super) fn matches(code: &[u8], opts: &ShaderOptions) -> bool {
    super::compute::SHADE_VERIFY.matches(code, opts)
}
