use pengvin_shader::ShaderOptions;

// Upstream 0.3.3 folded `final_gather_gfx103` into `compute::GATHER` (same
// bytes/digest/ABI); the Rdna1 arch gate lives in the registry entry.
pub(super) fn matches(code: &[u8], opts: &ShaderOptions) -> bool {
    super::compute::GATHER.matches(code, opts)
}
