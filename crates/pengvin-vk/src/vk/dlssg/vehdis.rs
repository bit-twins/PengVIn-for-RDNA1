//! Gate 3 opt-in vehicle disocclusion repair for the paced FSR 2x generated midpoint.
//!
//! Enabled only by `display.fsr_vehicle_disocclusion = true` (default false). Source-only and
//! fail-open: any failed precondition leaves the stock FSR generated midpoint untouched.
//! Reads the title's stencil aspect (exact value 66 = vehicles), previous-frame stencil classes
//! and previous real-frame snapshot (pinned ping-pong history), and the signed motion vectors.
//! Rewrites vehicle/background transition pixels of the generated midpoint, and on road pixels
//! (stencil 4) repairs the vehicle wake (motion-warped previous vehicle footprint) and the
//! screen-fixed road shading that the generated midpoint carries displaced (car shadow and
//! bottom vignette).

use std::ptr::null;

use crate::vk::context::VkContext;
use crate::vk::ffi::*;
use crate::vk::VkError;
use super::{Inputs, OwnImage, barrier, copy};

/// Exact vehicle stencil value (0x42). Never a bitmask: 64/3/7 collide.
pub(super) const VEHICLE_STENCIL: u32 = 66;

/// Motion vector sign convention: +1 if the title's vectors are `prev - curr`, -1 if `curr - prev`.
pub(super) const MV_SIGN: i32 = 1;

pub(super) fn is_vehicle_stencil(value: u32) -> bool {
    value == VEHICLE_STENCIL
}

/// Pure precondition check for repairing the generated midpoint this frame.
pub(super) struct RepairQuery {
    pub midpoints: usize,
    pub made: usize,
    pub reset: bool,
    pub has_prev: bool,
    pub depth_format: VkFormat,
    pub out_format: VkFormat,
    pub back_format: VkFormat,
    pub disp: [u32; 2],
    pub out_size: [u32; 2],
    pub render: [u32; 2],
    pub depth_size: [u32; 2],
    pub motion_size: [u32; 2],
    pub s8_sampled: bool,
}

pub(super) fn can_repair(q: &RepairQuery) -> bool {
    resources_ok(q) && !q.reset && q.has_prev
}

// A hard rejection issues NO Vulkan work. Missing history alone is different: it primes valid
// inputs for one frame without touching the generated output.
fn resources_ok(q: &RepairQuery) -> bool {
    q.midpoints == 1
        && q.made == 1
        && q.s8_sampled
        && q.depth_format == VK_FORMAT_D32_SFLOAT_S8_UINT
        && q.out_format == VK_FORMAT_R8G8B8A8_UNORM
        && q.back_format == VK_FORMAT_R8G8B8A8_UNORM
        && q.out_size == q.disp
        && q.depth_size == q.render
        && q.motion_size == q.render
        && q.render[0] > 0
        && q.render[1] > 0
        && q.disp[0] > 0
        && q.disp[1] > 0
        // The display-grid dispatch must visit every render texel when seeding the mask.
        && q.render[0] <= q.disp[0] && q.render[1] <= q.disp[1]
}

/// Previous-frame history validity (mask + real snapshot).
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct History {
    pub has_prev: bool,
}

impl History {
    pub(super) fn invalidate(&mut self) {
        self.has_prev = false;
    }

    /// A frame whose mask + real snapshot were written: the next frame has a valid previous frame.
    pub(super) fn after_write(&mut self) {
        self.has_prev = true;
    }
}

pub(super) struct VehDis {
    ctx: &'static VkContext,
    set: VkDescriptorSetLayout,
    layout: VkPipelineLayout,
    pipeline: VkPipeline,
    push: PFN_vkCmdPushDescriptorSetKHR,
    sampler: VkSampler,
    color_sampler: VkSampler,
    real_hist: [Option<OwnImage>; 2],
    mask_hist: [Option<OwnImage>; 2],
    disp: [u32; 2],
    render: [u32; 2],
    next: usize,
    history: History,
}

fn shader_words() -> Vec<u32> {
    let bytes = include_bytes!("vehdis.comp.spv");
    let mut words = Vec::with_capacity(bytes.len() / 4);
    for c in bytes.chunks_exact(4) {
        words.push(u32::from_le_bytes([c[0], c[1], c[2], c[3]]));
    }
    words
}

pub(super) fn source_ok(depth: VkFormat, motion: VkFormat, depth_size: [u32; 2], motion_size: [u32; 2], render: [u32; 2]) -> bool {
    depth == VK_FORMAT_D32_SFLOAT_S8_UINT && motion == VK_FORMAT_R16G16_SFLOAT
        && depth_size == render && motion_size == render && !render.contains(&0)
}

pub(super) fn copy_aspects(depth_aspect: VkFlags, stencil_view: bool) -> VkFlags {
    if stencil_view { depth_aspect | VK_IMAGE_ASPECT_STENCIL_BIT } else { depth_aspect }
}

fn supports_format(ctx: &VkContext, format: VkFormat, features: VkFlags) -> bool {
    let mut props = VkFormatProperties::default();
    // SAFETY: output and physical device are valid for this properties query.
    unsafe { (ctx.inst.get_physical_device_format_properties)(ctx.physical_device, format, &mut props) };
    props.optimalTilingFeatures & features == features
}

fn supported(ctx: &VkContext) -> bool {
    let mut caps = VkPhysicalDeviceFeatures2 { sType: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2,
        pNext: std::ptr::null_mut(), features: VkPhysicalDeviceFeatures::default() };
    // Device creation enables shaderStorageImageExtendedFormats whenever the physical device
    // advertises it (context.rs). The shader uses an r8ui storage image.
    unsafe { (ctx.inst.get_physical_device_features2)(ctx.physical_device, &mut caps) };
    const LINEAR: VkFlags = 0x1000; // VK_FORMAT_FEATURE_SAMPLED_IMAGE_FILTER_LINEAR_BIT
    let sampled = VK_FORMAT_FEATURE_SAMPLED_IMAGE_BIT;
    let storage = VK_FORMAT_FEATURE_STORAGE_IMAGE_BIT;
    caps.features.shaderStorageImageExtendedFormats != 0 && ctx.extensions.push_descriptor
        && ctx.dev.cmd_push_descriptor_set_khr.is_some()
        && supports_format(ctx, VK_FORMAT_D32_SFLOAT_S8_UINT, sampled)
        && supports_format(ctx, VK_FORMAT_R16G16_SFLOAT, sampled)
        && supports_format(ctx, VK_FORMAT_R8_UINT, sampled | storage)
        && supports_format(ctx, VK_FORMAT_R8G8B8A8_UNORM, sampled | storage | LINEAR)
}

// The VkImage is not mutable-format. For the integer stencil sampler, use the original
// D32_SFLOAT_S8_UINT view format and select only STENCIL (VUID-VkImageViewCreateInfo-image-01762).
pub(super) fn stencil_view(depth: &OwnImage) -> Option<VkImageView> {
    if depth.format != VK_FORMAT_D32_SFLOAT_S8_UINT || !supported(depth.ctx) {
        return None;
    }
    let mut range = depth.range();
    range.aspectMask = VK_IMAGE_ASPECT_STENCIL_BIT;
    let info = VkImageViewCreateInfo {
        sType: VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO, pNext: null(), flags: 0, image: depth.image,
        viewType: VK_IMAGE_VIEW_TYPE_2D, format: depth.format,
        components: VkComponentMapping::default(), subresourceRange: range,
    };
    let mut view = VK_NULL_HANDLE;
    // SAFETY: sibling sampled view of a live immutable-format image; held and destroyed by that
    // OwnImage (and hence by the command/present slot's existing Arc<Inputs>).
    let result = unsafe { (depth.ctx.dev.create_image_view)(depth.ctx.device, &info, null(), &mut view) };
    (result == VK_SUCCESS).then_some(view)
}

impl VehDis {
    pub(super) fn new(ctx: &'static VkContext) -> Option<Self> {
        let push = ctx.dev.cmd_push_descriptor_set_khr.filter(|_| ctx.extensions.push_descriptor)?;
        if !supported(ctx) {
            tracing::warn!("vehicle disocclusion: required sampled/storage formats unavailable; keeping stock");
            return None;
        }
        let bindings: [VkDescriptorSetLayoutBinding; 8] = std::array::from_fn(|k| VkDescriptorSetLayoutBinding {
            binding: k as u32,
            descriptorType: if matches!(k, 5 | 6) { VK_DESCRIPTOR_TYPE_STORAGE_IMAGE } else { VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER },
            descriptorCount: 1,
            stageFlags: VK_SHADER_STAGE_COMPUTE_BIT,
            pImmutableSamplers: null(),
        });
        let set_info = VkDescriptorSetLayoutCreateInfo {
            sType: VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO,
            pNext: null(),
            flags: VK_DESCRIPTOR_SET_LAYOUT_CREATE_PUSH_DESCRIPTOR_BIT,
            bindingCount: bindings.len() as u32,
            pBindings: bindings.as_ptr(),
        };
        let mut set = VK_NULL_HANDLE;
        if let Err(why) = VkError::check("vkCreateDescriptorSetLayout(vehdis)", unsafe {
            (ctx.dev.create_descriptor_set_layout)(ctx.device, &set_info, null(), &mut set)
        }) {
            tracing::warn!(%why, "vehicle disocclusion: descriptor layout failed; leaving the stock generated frame");
            return None;
        }
        let pc_range = VkPushConstantRange { stageFlags: VK_SHADER_STAGE_COMPUTE_BIT, offset: 0, size: 24 };
        let layout_info = VkPipelineLayoutCreateInfo {
            sType: VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO,
            pNext: null(),
            flags: 0,
            setLayoutCount: 1,
            pSetLayouts: &set,
            pushConstantRangeCount: 1,
            pPushConstantRanges: &pc_range,
        };
        let mut layout = VK_NULL_HANDLE;
        let layout_res = unsafe { (ctx.dev.create_pipeline_layout)(ctx.device, &layout_info, null(), &mut layout) };
        if layout_res != VK_SUCCESS {
            unsafe { (ctx.dev.destroy_descriptor_set_layout)(ctx.device, set, null()) };
            tracing::warn!("vehicle disocclusion: pipeline layout failed; leaving the stock generated frame");
            return None;
        }
        let words = shader_words();
        let module_info = VkShaderModuleCreateInfo {
            sType: VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO,
            pNext: null(),
            flags: 0,
            codeSize: words.len() * 4,
            pCode: words.as_ptr(),
        };
        let mut module = VK_NULL_HANDLE;
        let mod_res = unsafe { (ctx.dev.create_shader_module)(ctx.device, &module_info, null(), &mut module) };
        if mod_res != VK_SUCCESS {
            unsafe {
                (ctx.dev.destroy_pipeline_layout)(ctx.device, layout, null());
                (ctx.dev.destroy_descriptor_set_layout)(ctx.device, set, null());
            }
            tracing::warn!("vehicle disocclusion: shader module failed; leaving the stock generated frame");
            return None;
        }
        let pipe_info = VkComputePipelineCreateInfo {
            sType: VK_STRUCTURE_TYPE_COMPUTE_PIPELINE_CREATE_INFO,
            pNext: null(),
            flags: 0,
            stage: VkPipelineShaderStageCreateInfo {
                sType: VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO,
                pNext: null(),
                flags: 0,
                stage: VK_SHADER_STAGE_COMPUTE_BIT,
                module,
                pName: c"main".as_ptr(),
                pSpecializationInfo: null(),
            },
            layout,
            basePipelineHandle: VK_NULL_HANDLE,
            basePipelineIndex: -1,
        };
        let mut pipeline = VK_NULL_HANDLE;
        let pipe_res = unsafe { (ctx.dev.create_compute_pipelines)(ctx.device, VK_NULL_HANDLE, 1, &pipe_info, null(), &mut pipeline) };
        unsafe { (ctx.dev.destroy_shader_module)(ctx.device, module, null()) };
        if pipe_res != VK_SUCCESS {
            unsafe {
                (ctx.dev.destroy_pipeline_layout)(ctx.device, layout, null());
                (ctx.dev.destroy_descriptor_set_layout)(ctx.device, set, null());
            }
            tracing::warn!("vehicle disocclusion: compute pipeline failed; leaving the stock generated frame");
            return None;
        }
        let sampler_info = VkSamplerCreateInfo {
            sType: VK_STRUCTURE_TYPE_SAMPLER_CREATE_INFO,
            pNext: null(),
            flags: 0,
            magFilter: VK_FILTER_NEAREST,
            minFilter: VK_FILTER_NEAREST,
            mipmapMode: VK_SAMPLER_MIPMAP_MODE_NEAREST,
            addressModeU: VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE,
            addressModeV: VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE,
            addressModeW: VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE,
            mipLodBias: 0.0,
            anisotropyEnable: 0,
            maxAnisotropy: 1.0,
            compareEnable: 0,
            compareOp: VK_COMPARE_OP_NEVER,
            minLod: 0.0,
            maxLod: 0.0,
            borderColor: VK_BORDER_COLOR_FLOAT_TRANSPARENT_BLACK,
            unnormalizedCoordinates: 0,
        };
        let mut sampler = VK_NULL_HANDLE;
        let samp_res = unsafe { (ctx.dev.create_sampler)(ctx.device, &sampler_info, null(), &mut sampler) };
        if samp_res != VK_SUCCESS {
            unsafe {
                (ctx.dev.destroy_pipeline)(ctx.device, pipeline, null());
                (ctx.dev.destroy_pipeline_layout)(ctx.device, layout, null());
                (ctx.dev.destroy_descriptor_set_layout)(ctx.device, set, null());
            }
            tracing::warn!("vehicle disocclusion: sampler failed; leaving the stock generated frame");
            return None;
        }
        let color_sampler_info = VkSamplerCreateInfo {
            magFilter: VK_FILTER_LINEAR,
            minFilter: VK_FILTER_LINEAR,
            mipmapMode: VK_SAMPLER_MIPMAP_MODE_LINEAR,
            ..sampler_info
        };
        let mut color_sampler = VK_NULL_HANDLE;
        let csamp_res = unsafe { (ctx.dev.create_sampler)(ctx.device, &color_sampler_info, null(), &mut color_sampler) };
        if csamp_res != VK_SUCCESS {
            unsafe {
                (ctx.dev.destroy_sampler)(ctx.device, sampler, null());
                (ctx.dev.destroy_pipeline)(ctx.device, pipeline, null());
                (ctx.dev.destroy_pipeline_layout)(ctx.device, layout, null());
                (ctx.dev.destroy_descriptor_set_layout)(ctx.device, set, null());
            }
            tracing::warn!("vehicle disocclusion: linear color sampler failed; leaving the stock generated frame");
            return None;
        }
        tracing::info!("vehicle disocclusion repair: enabled (opt-in display.fsr_vehicle_disocclusion)");
        Some(Self {
            ctx,
            set,
            layout,
            pipeline,
            push,
            sampler,
            color_sampler,
            real_hist: [None, None],
            mask_hist: [None, None],
            disp: [0, 0],
            render: [0, 0],
            next: 0,
            history: History::default(),
        })
    }

    pub(super) fn invalidate(&mut self) {
        self.history.invalidate();
    }

    fn ensure(&mut self, disp: [u32; 2], render: [u32; 2]) -> bool {
        if self.disp == disp && self.render == render && self.real_hist[0].is_some() && self.mask_hist[0].is_some() {
            return true;
        }
        // A change of internal render size need not recreate the FG engine. Earlier queue
        // submissions can still reference old history; drain only on an actual resize.
        if self.real_hist[0].is_some() && self.ctx.graphics_queue().wait_idle(self.ctx).is_err() {
            return false;
        }
        self.real_hist = [None, None];
        self.mask_hist = [None, None];
        self.history.invalidate();
        self.next = 0;
        let real_usage = VK_IMAGE_USAGE_TRANSFER_DST_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT | VK_IMAGE_USAGE_SAMPLED_BIT;
        let mask_usage = VK_IMAGE_USAGE_STORAGE_BIT | VK_IMAGE_USAGE_SAMPLED_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT;
        let mut real = [None, None];
        let mut mask = [None, None];
        for k in 0..2 {
            let Ok(r) = OwnImage::new(self.ctx, disp, VK_FORMAT_R8G8B8A8_UNORM, real_usage, VK_IMAGE_ASPECT_COLOR_BIT, "vehdis real history") else {
                return false;
            };
            let Ok(m) = OwnImage::new(self.ctx, render, VK_FORMAT_R8_UINT, mask_usage, VK_IMAGE_ASPECT_COLOR_BIT, "vehdis mask history") else {
                return false;
            };
            real[k] = Some(r);
            mask[k] = Some(m);
        }
        self.real_hist = real;
        self.mask_hist = mask;
        self.disp = disp;
        self.render = render;
        true
    }

    /// Runs the repair (or history-only pass when `has_prev` is false) for one paced 2x frame.
    /// `mv_sign`: +1 if the title's motion vectors are `prev - curr`, -1 if `curr - prev`.
    pub(super) fn run(&mut self, cmd: VkCommandBuffer, out: &OwnImage, back: &OwnImage, inputs: &Inputs, render: [u32; 2], reset: bool, mv_sign: i32) {
        let disp = back.size;
        let Some(sview) = inputs.depth.vehdis_stencil.get().copied().flatten() else {
            self.history.invalidate();
            return;
        };
        let mut q = RepairQuery {
            midpoints: 1,
            made: 1,
            reset,
            has_prev: self.history.has_prev,
            depth_format: inputs.depth.format,
            out_format: out.format,
            back_format: back.format,
            disp,
            out_size: out.size,
            render,
            depth_size: inputs.depth.size,
            motion_size: inputs.motion.size,
            s8_sampled: true, // a compatible sampled stencil view was created for this input
        };
        if !resources_ok(&q) || !self.ensure(disp, render) {
            self.history.invalidate();
            return;
        }
        if reset {
            self.history.invalidate();
        }
        q.has_prev = self.history.has_prev;
        let repair = can_repair(&q);
        let prev = 1 - self.next;
        let cur = self.next;
        // Move history images to GENERAL on first use.
        let mut bars: Vec<VkImageMemoryBarrier2> = Vec::new();
        for img in [self.real_hist[prev].as_ref(), self.real_hist[cur].as_ref(), self.mask_hist[prev].as_ref(), self.mask_hist[cur].as_ref()].into_iter().flatten() {
            if let Some(b) = img.to_general() {
                bars.push(b);
            }
        }
        if !bars.is_empty() {
            barrier(self.ctx, cmd, &bars);
        }
        let (Some(prev_real), Some(prev_mask), Some(cur_mask)) = (self.real_hist[prev].as_ref(), self.mask_hist[prev].as_ref(), self.mask_hist[cur].as_ref()) else {
            self.history.invalidate();
            return;
        };
        let Some(cur_real) = self.real_hist[cur].as_ref() else {
            self.history.invalidate();
            return;
        };
        let img = |view: VkImageView, sampler: VkSampler| VkDescriptorImageInfo { sampler, imageView: view, imageLayout: VK_IMAGE_LAYOUT_GENERAL };
        let infos = [
            img(sview, self.sampler),
            img(prev_mask.view, self.sampler),
            img(back.view, self.color_sampler),
            img(prev_real.view, self.color_sampler),
            img(inputs.motion.view, self.sampler),
            img(out.view, VK_NULL_HANDLE),
            img(cur_mask.view, VK_NULL_HANDLE),
            img(cur_real.view, self.sampler), // binding 7: immutable stock midpoint until this dispatch completes
        ];
        let writes: [VkWriteDescriptorSet; 8] = std::array::from_fn(|k| VkWriteDescriptorSet {
            sType: VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET,
            pNext: null(),
            dstSet: VK_NULL_HANDLE,
            dstBinding: k as u32,
            dstArrayElement: 0,
            descriptorCount: 1,
            descriptorType: if matches!(k, 5 | 6) { VK_DESCRIPTOR_TYPE_STORAGE_IMAGE } else { VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER },
            pImageInfo: &infos[k],
            pBufferInfo: null(),
            pTexelBufferView: null(),
        });
        let pc: [i32; 6] = [
            render[0] as i32,
            render[1] as i32,
            disp[0] as i32,
            disp[1] as i32,
            if repair { 1 } else { 0 },
            mv_sign,
        ];
        barrier(self.ctx, cmd, &[]);
        if repair {
            // Stock midpoint is stable after engine.generate and the barrier above. The write-side real
            // history slot is free until we publish today's REAL frame below (prev != cur). A separate
            // input is required: filtering uGen neighbours while other invocations write uGen is a race.
            copy(self.ctx, cmd, out.image, cur_real.image, VK_IMAGE_ASPECT_COLOR_BIT, disp);
            barrier(self.ctx, cmd, &[]); // transfer write -> compute read; transfer read -> compute write
        }
        unsafe {
            (self.ctx.dev.cmd_bind_pipeline)(cmd, VK_PIPELINE_BIND_POINT_COMPUTE, self.pipeline);
            (self.push)(cmd, VK_PIPELINE_BIND_POINT_COMPUTE, self.layout, 0, writes.len() as u32, writes.as_ptr());
            (self.ctx.dev.cmd_push_constants)(cmd, self.layout, VK_SHADER_STAGE_COMPUTE_BIT, 0, 24, pc.as_ptr().cast());
            (self.ctx.dev.cmd_dispatch)(cmd, disp[0].div_ceil(16), disp[1].div_ceil(16), 1);
        }
        barrier(self.ctx, cmd, &[]);
        // Snapshot the current real frame for the next frame's previous-real history.
        copy(self.ctx, cmd, back.image, cur_real.image, VK_IMAGE_ASPECT_COLOR_BIT, disp);
        barrier(self.ctx, cmd, &[]);
        self.next = prev;
        self.history.after_write();
    }
}

impl Drop for VehDis {
    fn drop(&mut self) {
        let (dev, device) = (&self.ctx.dev, self.ctx.device);
        self.real_hist = [None, None];
        self.mask_hist = [None, None];
        unsafe {
            if self.color_sampler != VK_NULL_HANDLE {
                (dev.destroy_sampler)(device, self.color_sampler, null());
            }
            if self.sampler != VK_NULL_HANDLE {
                (dev.destroy_sampler)(device, self.sampler, null());
            }
            if self.pipeline != VK_NULL_HANDLE {
                (dev.destroy_pipeline)(device, self.pipeline, null());
            }
            if self.layout != VK_NULL_HANDLE {
                (dev.destroy_pipeline_layout)(device, self.layout, null());
            }
            if self.set != VK_NULL_HANDLE {
                (dev.destroy_descriptor_set_layout)(device, self.set, null());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vehicle_stencil_matches_only_66() {
        assert!(is_vehicle_stencil(66));
        for v in [0u32, 2, 3, 4, 7, 16, 64, 65, 69, 255] {
            assert!(!is_vehicle_stencil(v), "value {v} must not be a vehicle");
        }
    }

    fn good() -> RepairQuery {
        RepairQuery {
            midpoints: 1,
            made: 1,
            reset: false,
            has_prev: true,
            depth_format: VK_FORMAT_D32_SFLOAT_S8_UINT,
            out_format: VK_FORMAT_R8G8B8A8_UNORM,
            back_format: VK_FORMAT_R8G8B8A8_UNORM,
            disp: [1920, 1080],
            out_size: [1920, 1080],
            render: [1280, 720],
            depth_size: [1280, 720],
            motion_size: [1280, 720],
            s8_sampled: true,
        }
    }

    #[test]
    fn can_repair_all_good() {
        assert!(can_repair(&good()));
    }

    #[test]
    fn can_repair_fails_open_on_each_precondition() {
        let mut q = good();
        q.reset = true;
        assert!(!can_repair(&q), "reset must skip the repair");
        let mut q = good();
        q.has_prev = false;
        assert!(!can_repair(&q), "first frame after reset must skip the repair");
        let mut q = good();
        q.midpoints = 2;
        assert!(!can_repair(&q), "more than one generated midpoint must skip");
        let mut q = good();
        q.midpoints = 0;
        assert!(!can_repair(&q));
        let mut q = good();
        q.made = 0;
        assert!(!can_repair(&q), "failed SDK generation must skip");
        let mut q = good();
        q.s8_sampled = false;
        assert!(!can_repair(&q), "missing S8_UINT sample support must skip");
        let mut q = good();
        q.depth_format = VK_FORMAT_D32_SFLOAT;
        assert!(!can_repair(&q));
        let mut q = good();
        q.out_format = VK_FORMAT_A2B10G10R10_UNORM_PACK32;
        assert!(!can_repair(&q));
        let mut q = good();
        q.disp = [1920, 1200];
        assert!(!can_repair(&q), "display extent mismatch must skip");
        let mut q = good();
        q.motion_size = [960, 540];
        assert!(!can_repair(&q), "render extent mismatch must skip");
    }

    #[test]
    fn unsupported_inputs_skip_even_history_only() {
        let mut q = good();
        q.has_prev = false;
        q.reset = true;
        assert!(resources_ok(&q)); // a valid first frame can seed
        assert!(!can_repair(&q));  // but never repair yet
        q.out_format = VK_FORMAT_A2B10G10R10_UNORM_PACK32;
        assert!(!resources_ok(&q));
        q = good();
        q.render = [2560, 1440];
        q.depth_size = q.render;
        q.motion_size = q.render;
        assert!(!resources_ok(&q));
        let d = VK_FORMAT_D32_SFLOAT_S8_UINT;
        let m = VK_FORMAT_R16G16_SFLOAT;
        let size = [1280, 720];
        assert!(source_ok(d, m, size, size, size));
        assert!(!source_ok(VK_FORMAT_D32_SFLOAT, m, size, size, size));
        assert!(!source_ok(d, VK_FORMAT_R32_SFLOAT, size, size, size));
        assert!(!source_ok(d, m, size, [640, 360], size));
        assert!(!source_ok(d, m, [0, 0], [0, 0], [0, 0]));
        assert_eq!(copy_aspects(VK_IMAGE_ASPECT_DEPTH_BIT, false), VK_IMAGE_ASPECT_DEPTH_BIT);
        assert_eq!(copy_aspects(VK_IMAGE_ASPECT_DEPTH_BIT, true), VK_IMAGE_ASPECT_DEPTH_BIT | VK_IMAGE_ASPECT_STENCIL_BIT);
    }

    #[test]
    fn history_resets_cleanly() {
        let mut h = History::default();
        assert!(!h.has_prev);
        h.after_write();
        assert!(h.has_prev);
        h.invalidate();
        assert!(!h.has_prev);
        h.after_write();
        assert!(h.has_prev);
    }

    #[test]
    fn shader_words_are_a_spirv_module() {
        let w = shader_words();
        assert!(w.len() > 5);
        assert_eq!(w[0], 0x0723_0203, "SPIR-V magic");
        assert_eq!((w[1] >> 16) & 0xff, 1, "SPIR-V major version 1");
        assert!(w[3] > 0, "SPIR-V id bound");
        assert_eq!(w[4], 0, "SPIR-V schema");
    }

    #[test]
    fn shader_luma_scale_matches_255_thresholds() {
        let src = include_str!("vehdis.comp");
        assert!(
            src.contains("(c.r + c.g + c.b) * (255.0 / 3.0)"),
            "mean_rgb must scale normalized 0..1 colour into 0..255 luma units"
        );
        assert!(src.contains("const float FEATHER_LO = 2.0;"));
        assert!(src.contains("const float FEATHER_HI = 4.5;"));
        assert!(src.contains("const float STAB_LO = 3.5;"));
        assert!(src.contains("const float STAB_HI = 7.0;"));
        assert!(src.contains("const float SRC_LP_MIN = 14.0;"));
        assert!(src.contains("const float DST_LP_MIN = 8.0;"));
        assert!(src.contains("lp_prev_real(mid, previous)"));
        assert!(src.contains("src_road_clear(r_src)"));
        assert!(src.contains("if (stencil_at(rq) == ROAD)"));
    }
}
