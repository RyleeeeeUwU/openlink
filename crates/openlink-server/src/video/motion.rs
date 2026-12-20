//! SteamVR's motion smoothing: when the game did not deliver a new frame for a vsync, the frame
//! the headset gets is synthesized from the game's last two.
//!
//! SteamVR does this itself only for headsets its compositor drives. With a driver in direct
//! mode it only offers the setting and leaves pacing the game (the driver's `smoothing.rs`) and
//! the picture to the driver. The picture is made here, where the frames already are on the GPU,
//! with compute shaders that run on any vendor's GPU (SteamVR's own uses AMD's and NVIDIA's
//! motion estimation hardware).
//!
//! For each new game frame the eyes are kept as a small luma pyramid ([`Motion::record_frame`],
//! a fraction of a millisecond). For a frame the game missed, [`Motion::record_shift`] matches
//! the last two pyramids block by block, with the head's rotation between them taken out, carries
//! that motion on to the missing frame's time, and the converter reads the game's last picture
//! shifted by it. The result keeps the orientation the game's frame was rendered with, and the
//! headset reprojects it from there like any other.

use super::import::color_range;
use super::vk::{check, compute_pipeline, Context, Result, Undo};
use ash::vk;
use openlink_protocol::Fov;
use std::thread::JoinHandle;

/// Levels of the luma pyramid.
const LEVELS: u32 = 4;
/// Width of the largest level: a fourth of a Quest 3's eye. Motion comes out finer than its
/// pixels (the search interpolates), and the cost does not grow with the headset's resolution.
const WIDTH: u32 = 768;
/// Pixels of a motion block's side, at every level (`BLOCK` in motion_search.comp).
const BLOCK: u32 = 8;
/// The game's frames may be at most this far apart. Further, whatever moved is somewhere else
/// entirely, and a loading screen or a hitch is not motion.
const MAX_INTERVAL_NS: i64 = 100_000_000;

/// Row-major 3x4 pose, as frames carry it.
type Pose34 = [[f32; 4]; 3];

/// A game frame held as a pyramid.
#[derive(Debug, Clone, Copy)]
struct Kept {
    content: u64,
    present_ns: i64,
    pose: Pose34,
}

/// What the last two game frames say about a frame for `present_ns`: how far past the newer one
/// it is, as a fraction of the interval between them, and the pose to label it with. `None` if
/// they say nothing useful.
fn extrapolate(previous: &Kept, current: &Kept, present_ns: i64) -> Option<(f32, Pose34)> {
    let interval = current.present_ns - previous.present_ns;
    let past = present_ns - current.present_ns;
    if interval <= 0 || interval > MAX_INTERVAL_NS || past <= 0 {
        return None;
    }
    // Never further than one interval: past that the guess gets worse, not better.
    let ahead = (past as f32 / interval as f32).min(1.0);
    // The picture keeps the orientation it was rendered with, but is carried on along the
    // head's movement.
    let mut pose = current.pose;
    for (row, before) in pose.iter_mut().zip(&previous.pose) {
        row[3] += ahead * (row[3] - before[3]);
    }
    Some((ahead, pose))
}

/// Rows of the rotation taking directions in the current frame's head space to the previous
/// frame's.
fn rotation_between(previous: &Pose34, current: &Pose34) -> [[f32; 4]; 3] {
    let mut r = [[0.0; 4]; 3];
    for (i, row) in r.iter_mut().enumerate() {
        for (j, v) in row.iter_mut().take(3).enumerate() {
            *v = (0..3).map(|k| previous[k][i] * current[k][j]).sum();
        }
    }
    r
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SearchPush {
    fov: [[f32; 4]; 2],
    rotation: [[f32; 4]; 3],
    level: i32,
    coarsest: i32,
}

/// A two-layer image (one per eye), always in `GENERAL`.
struct Image {
    image: vk::Image,
    memory: vk::DeviceMemory,
    /// All levels, for sampling.
    view: vk::ImageView,
    /// One per level, for writing.
    levels: Vec<vk::ImageView>,
}

impl Image {
    fn new(ctx: &Context, format: vk::Format, width: u32, height: u32, levels: u32) -> Result<Self> {
        let d = &ctx.device;
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D { width, height, depth: 1 })
            .mip_levels(levels)
            .array_layers(2)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(vk::ImageUsageFlags::STORAGE | vk::ImageUsageFlags::SAMPLED)
            .initial_layout(vk::ImageLayout::UNDEFINED);
        let mut undo = Undo::new(ctx);
        // SAFETY: valid create infos; every step undone if a later one fails.
        unsafe {
            let image = check(d.create_image(&info, None), "vkCreateImage (motion)")?;
            undo.push(move |c| c.device.destroy_image(image, None));
            let memory = ctx.bind_image_memory(image, vk::MemoryPropertyFlags::DEVICE_LOCAL)?;
            undo.push(move |c| c.device.free_memory(memory, None));
            let mut views = Vec::new();
            for (base, count) in std::iter::once((0, levels)).chain((0..levels).map(|l| (l, 1))) {
                let range = color_range().base_mip_level(base).level_count(count).layer_count(2);
                let view = check(
                    d.create_image_view(
                        &vk::ImageViewCreateInfo::default()
                            .image(image)
                            .view_type(vk::ImageViewType::TYPE_2D_ARRAY)
                            .format(format)
                            .subresource_range(range),
                        None,
                    ),
                    "vkCreateImageView (motion)",
                )?;
                undo.push(move |c| c.device.destroy_image_view(view, None));
                views.push(view);
            }
            undo.disarm();
            let view = views.remove(0);
            Ok(Self { image, memory, view, levels: views })
        }
    }

    /// # Safety
    /// The GPU no longer uses the image.
    unsafe fn destroy(&self, ctx: &Context) {
        let d = &ctx.device;
        self.levels.iter().chain([&self.view]).for_each(|&v| d.destroy_image_view(v, None));
        d.destroy_image(self.image, None);
        d.free_memory(self.memory, None);
    }
}

/// The shaders. Compiled on a thread of their own ([`compile`]): a GPU driver takes from a
/// fifth of a second to, for an earlier version of the search on AMD, 17 s the first time, and
/// the video thread would stop the stream for as long.
const SHADERS: [&[u8]; 5] = [
    include_bytes!(concat!(env!("OUT_DIR"), "/motion_luma.comp.spv")),
    include_bytes!(concat!(env!("OUT_DIR"), "/motion_down.comp.spv")),
    include_bytes!(concat!(env!("OUT_DIR"), "/motion_search.comp.spv")),
    include_bytes!(concat!(env!("OUT_DIR"), "/motion_filter.comp.spv")),
    include_bytes!(concat!(env!("OUT_DIR"), "/motion_project.comp.spv")),
];
const LUMA: usize = 0;
const DOWN: usize = 1;
const SEARCH: usize = 2;
const FILTER: usize = 3;
const PROJECT: usize = 4;

/// Descriptor sets: per slot one for the luma pass and one per smaller level, per slot one per
/// level of the search, and the filter's and projection's.
const SETS: u32 = 2 * LEVELS + 2 * LEVELS + 2;

fn compile(d: &ash::Device, layout: vk::PipelineLayout) -> Result<Vec<vk::Pipeline>> {
    let mut pipelines = Vec::new();
    for spirv in SHADERS {
        match compute_pipeline(d, spirv, layout) {
            Ok(p) => pipelines.push(p),
            Err(e) => {
                // SAFETY: made above, never used.
                pipelines.into_iter().for_each(|p| unsafe { d.destroy_pipeline(p, None) });
                return Err(e);
            }
        }
    }
    Ok(pipelines)
}

pub struct Motion {
    width: u32,
    height: u32,
    set_layout: vk::DescriptorSetLayout,
    layout: vk::PipelineLayout,
    /// In [`SHADERS`]' order; empty until [`Motion::ready`].
    pipelines: Vec<vk::Pipeline>,
    compiling: Option<JoinHandle<Result<Vec<vk::Pipeline>>>>,
    pool: vk::DescriptorPool,
    sampler: vk::Sampler,
    /// Luma pyramids of the last two game frames, used in turn.
    luma: [Image; 2],
    /// Motion per block, per level.
    fields: Vec<Image>,
    filtered: Image,
    shift: Image,
    /// `[slot][level]`: level 0 is the luma pass, the others shrink the level before.
    build_sets: [Vec<vk::DescriptorSet>; 2],
    /// `[slot of the current frame][level]`.
    search_sets: [Vec<vk::DescriptorSet>; 2],
    filter_set: vk::DescriptorSet,
    project_set: vk::DescriptorSet,
    kept: [Option<Kept>; 2],
    /// Slot of the newest game frame.
    current: usize,
    /// The game frame `filtered` holds the motion up to.
    searched: Option<u64>,
    fresh: bool,
}

impl Motion {
    /// For eyes of `eye_width` x `eye_height` (only their shape matters).
    pub fn new(ctx: &Context, eye_width: u32, eye_height: u32) -> Result<Self> {
        let d = &ctx.device;
        // A whole number of blocks at the smallest level.
        let unit = BLOCK << (LEVELS - 1);
        let width = WIDTH;
        let height = (WIDTH as f32 * eye_height as f32 / eye_width.max(1) as f32 / unit as f32).round().clamp(4.0, 32.0) as u32 * unit;
        let sampled = vk::DescriptorType::COMBINED_IMAGE_SAMPLER;
        let bindings: Vec<_> = (0..6)
            .map(|i| {
                vk::DescriptorSetLayoutBinding::default()
                    .binding(i)
                    .descriptor_type(if i == 5 { vk::DescriptorType::STORAGE_IMAGE } else { sampled })
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE)
            })
            .collect();
        let mut undo = Undo::new(ctx);
        // SAFETY: valid create infos throughout; every step undone if a later one fails.
        unsafe {
            let set_layout = check(
                d.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings), None),
                "vkCreateDescriptorSetLayout (motion)",
            )?;
            undo.push(move |c| c.device.destroy_descriptor_set_layout(set_layout, None));
            let push = [vk::PushConstantRange::default().stage_flags(vk::ShaderStageFlags::COMPUTE).size(128)];
            let set_layouts = [set_layout];
            let layout = check(
                d.create_pipeline_layout(
                    &vk::PipelineLayoutCreateInfo::default().set_layouts(&set_layouts).push_constant_ranges(&push),
                    None,
                ),
                "vkCreatePipelineLayout (motion)",
            )?;
            undo.push(move |c| c.device.destroy_pipeline_layout(layout, None));
            let sampler = check(
                d.create_sampler(
                    &vk::SamplerCreateInfo::default()
                        .mag_filter(vk::Filter::LINEAR)
                        .min_filter(vk::Filter::LINEAR)
                        .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                        .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                        .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                        .max_lod(vk::LOD_CLAMP_NONE),
                    None,
                ),
                "vkCreateSampler (motion)",
            )?;
            undo.push(move |c| c.device.destroy_sampler(sampler, None));
            let sizes = [
                vk::DescriptorPoolSize { ty: sampled, descriptor_count: 5 * SETS },
                vk::DescriptorPoolSize { ty: vk::DescriptorType::STORAGE_IMAGE, descriptor_count: SETS },
            ];
            let pool = check(
                d.create_descriptor_pool(&vk::DescriptorPoolCreateInfo::default().max_sets(SETS).pool_sizes(&sizes), None),
                "vkCreateDescriptorPool (motion)",
            )?;
            undo.push(move |c| c.device.destroy_descriptor_pool(pool, None));
            let set_layouts = vec![set_layout; SETS as usize];
            let mut sets = check(
                d.allocate_descriptor_sets(
                    &vk::DescriptorSetAllocateInfo::default().descriptor_pool(pool).set_layouts(&set_layouts),
                ),
                "vkAllocateDescriptorSets (motion)",
            )?
            .into_iter();

            let mut image = |format, w, h, levels| -> Result<Image> {
                let i = Image::new(ctx, format, w, h, levels)?;
                let (image, memory, view, views) = (i.image, i.memory, i.view, i.levels.clone());
                undo.push(move |c| Image { image, memory, view, levels: views }.destroy(c));
                Ok(i)
            };
            let vectors = vk::Format::R16G16B16A16_SFLOAT;
            let luma = [
                image(vk::Format::R8_UNORM, width, height, LEVELS)?,
                image(vk::Format::R8_UNORM, width, height, LEVELS)?,
            ];
            let mut fields = Vec::new();
            for l in 0..LEVELS {
                fields.push(image(vectors, (width >> l) / BLOCK, (height >> l) / BLOCK, 1)?);
            }
            let filtered = image(vectors, width / BLOCK, height / BLOCK, 1)?;
            // Twice as fine as the blocks, for where moving things end.
            let shift = image(vectors, 2 * width / BLOCK, 2 * height / BLOCK, 1)?;
            undo.disarm();

            // `reads`: images by binding; `writes`: binding 5.
            let mut set = |reads: &[(u32, vk::ImageView)], writes: vk::ImageView| {
                let set = sets.next().expect("as many as SETS");
                let info = |view| {
                    [vk::DescriptorImageInfo::default().sampler(sampler).image_view(view).image_layout(vk::ImageLayout::GENERAL)]
                };
                let write = |binding, ty, info: &[vk::DescriptorImageInfo]| {
                    let w = vk::WriteDescriptorSet::default().dst_set(set).dst_binding(binding).descriptor_type(ty).image_info(info);
                    d.update_descriptor_sets(&[w], &[]);
                };
                reads.iter().for_each(|&(b, view)| write(b, sampled, &info(view)));
                write(5, vk::DescriptorType::STORAGE_IMAGE, &info(writes));
                set
            };
            let build_sets = [0, 1].map(|s: usize| {
                let pyramid = &luma[s];
                // The luma pass's eyes are bound per frame.
                pyramid.levels.iter().map(|&level| set(&[(2, pyramid.view)], level)).collect()
            });
            let search_sets = [0, 1].map(|s: usize| {
                (0..LEVELS as usize)
                    .map(|l| {
                        // The smallest level does not read a parent, but the binding must be valid.
                        let parent = fields.get(l + 1).unwrap_or(&filtered);
                        set(&[(2, luma[s].view), (3, luma[1 - s].view), (4, parent.view)], fields[l].levels[0])
                    })
                    .collect()
            });
            let filter_set = set(&[(4, fields[0].view)], filtered.levels[0]);
            let project_set = set(&[(4, filtered.view)], shift.levels[0]);
            // Last: from here nothing fails, so `destroy` is there to wait for the thread.
            let device = d.clone();
            let compiling = std::thread::spawn(move || compile(&device, layout));
            Ok(Self {
                width,
                height,
                set_layout,
                layout,
                pipelines: Vec::new(),
                compiling: Some(compiling),
                pool,
                sampler,
                luma,
                fields,
                filtered,
                shift,
                build_sets,
                search_sets,
                filter_set,
                project_set,
                kept: [None; 2],
                current: 0,
                searched: None,
                fresh: true,
            })
        }
    }

    /// Whether the shaders are compiled; nothing may be recorded before. `wait`: until they are.
    pub fn ready(&mut self, wait: bool) -> Result<bool> {
        if let Some(thread) = self.compiling.take_if(|t| wait || t.is_finished()) {
            self.pipelines = thread.join().map_err(|_| "compiling the shaders panicked")??;
        }
        Ok(!self.pipelines.is_empty())
    }

    /// The shift per place of a synthesized frame, for the converter (in `GENERAL`).
    pub fn shift_view(&self) -> vk::ImageView {
        self.shift.view
    }

    /// Whether `content` is the newest game frame kept: a frame carrying it again repeats it.
    pub fn holds(&self, content: u64) -> bool {
        self.kept[self.current].is_some_and(|k| k.content == content)
    }

    /// Records keeping a new game frame. The eye textures must be in
    /// `SHADER_READ_ONLY_OPTIMAL`; only call while no submitted work uses this object.
    #[allow(clippy::too_many_arguments)]
    pub fn record_frame(
        &mut self,
        ctx: &Context,
        cmd: vk::CommandBuffer,
        eyes: [vk::ImageView; 2],
        bounds: [[f32; 4]; 2],
        content: u64,
        present_ns: i64,
        pose: Pose34,
    ) {
        self.prepare(ctx, cmd);
        self.current = 1 - self.current;
        self.kept[self.current] = Some(Kept { content, present_ns, pose });
        let sets = &self.build_sets[self.current];
        for (binding, view) in eyes.into_iter().enumerate() {
            let info = [vk::DescriptorImageInfo::default()
                .sampler(self.sampler)
                .image_view(view)
                .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
            let write = vk::WriteDescriptorSet::default()
                .dst_set(sets[0])
                .dst_binding(binding as u32)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(&info);
            // SAFETY: valid set, not in use (caller's contract).
            unsafe { ctx.device.update_descriptor_sets(&[write], &[]) };
        }
        self.pass(ctx, cmd, LUMA, sets[0], &bounds, (self.width, self.height));
        for l in 1..LEVELS {
            self.pass(ctx, cmd, DOWN, sets[l as usize], &(l as i32 - 1), (self.width >> l, self.height >> l));
        }
    }

    /// Records finding the shift for a frame at `present_ns` that repeats the newest game frame.
    /// Returns the pose the synthesized frame has, or `None` (nothing recorded) if the last two
    /// game frames do not allow one.
    pub fn record_shift(&mut self, ctx: &Context, cmd: vk::CommandBuffer, fov: &[Fov; 2], present_ns: i64) -> Option<Pose34> {
        let (current, previous) = (self.kept[self.current]?, self.kept[1 - self.current]?);
        let (ahead, pose) = extrapolate(&previous, &current, present_ns)?;
        // With a game at a third of the rate or less, one search serves several frames.
        if self.searched != Some(current.content) {
            for l in (0..LEVELS).rev() {
                let push = SearchPush {
                    fov: fov.map(|f| [f.angle_left.tan(), f.angle_right.tan(), f.angle_up.tan(), f.angle_down.tan()]),
                    rotation: rotation_between(&previous.pose, &current.pose),
                    level: l as i32,
                    coarsest: (l == LEVELS - 1) as i32,
                };
                let size = ((self.width >> l) / BLOCK, (self.height >> l) / BLOCK);
                self.pass(ctx, cmd, SEARCH, self.search_sets[self.current][l as usize], &push, size);
            }
            self.pass(ctx, cmd, FILTER, self.filter_set, &0i32, (self.width / BLOCK, self.height / BLOCK));
            self.searched = Some(current.content);
        }
        let size = (2 * self.width / BLOCK, 2 * self.height / BLOCK);
        self.pass(ctx, cmd, PROJECT, self.project_set, &ahead, size);
        Some(pose)
    }

    /// Records one shader over `size` pixels of both eyes, and the barrier that lets the next
    /// one (or the converter) read what it wrote.
    fn pass<P: Copy>(&self, ctx: &Context, cmd: vk::CommandBuffer, shader: usize, set: vk::DescriptorSet, push: &P, size: (u32, u32)) {
        const { assert!(std::mem::size_of::<P>() <= 128) };
        let d = &ctx.device;
        let written = [vk::MemoryBarrier2::default()
            .src_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
            .src_access_mask(vk::AccessFlags2::SHADER_STORAGE_WRITE)
            .dst_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
            .dst_access_mask(vk::AccessFlags2::SHADER_SAMPLED_READ | vk::AccessFlags2::SHADER_STORAGE_WRITE)];
        // SAFETY: recording into a command buffer in the recording state; all handles valid;
        // `P` is one of this module's padding-free push constant types.
        unsafe {
            d.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::COMPUTE, self.pipelines[shader]);
            d.cmd_bind_descriptor_sets(cmd, vk::PipelineBindPoint::COMPUTE, self.layout, 0, &[set], &[]);
            let bytes = std::slice::from_raw_parts((push as *const P).cast(), std::mem::size_of::<P>());
            d.cmd_push_constants(cmd, self.layout, vk::ShaderStageFlags::COMPUTE, 0, bytes);
            d.cmd_dispatch(cmd, size.0.div_ceil(8), size.1.div_ceil(8), 2);
            d.cmd_pipeline_barrier2(cmd, &vk::DependencyInfo::default().memory_barriers(&written));
        }
    }

    /// On first use, puts every image in `GENERAL`, where they stay.
    fn prepare(&mut self, ctx: &Context, cmd: vk::CommandBuffer) {
        if !std::mem::take(&mut self.fresh) {
            return;
        }
        let barriers: Vec<_> = self
            .images()
            .map(|i| {
                vk::ImageMemoryBarrier2::default()
                    .image(i.image)
                    .subresource_range(color_range().level_count(vk::REMAINING_MIP_LEVELS).layer_count(2))
                    .old_layout(vk::ImageLayout::UNDEFINED)
                    .new_layout(vk::ImageLayout::GENERAL)
                    .dst_stage_mask(vk::PipelineStageFlags2::COMPUTE_SHADER)
                    .dst_access_mask(vk::AccessFlags2::SHADER_SAMPLED_READ | vk::AccessFlags2::SHADER_STORAGE_WRITE)
            })
            .collect();
        // SAFETY: recording into a command buffer in the recording state.
        unsafe { ctx.device.cmd_pipeline_barrier2(cmd, &vk::DependencyInfo::default().image_memory_barriers(&barriers)) };
    }

    fn images(&self) -> impl Iterator<Item = &Image> {
        self.luma.iter().chain(&self.fields).chain([&self.filtered, &self.shift])
    }

    pub fn destroy(mut self, ctx: &Context) {
        let d = &ctx.device;
        // The compiler thread uses the device and the layout.
        let _ = self.ready(true);
        // SAFETY: the caller guarantees the GPU is idle.
        unsafe {
            self.images().for_each(|i| i.destroy(ctx));
            d.destroy_sampler(self.sampler, None);
            d.destroy_descriptor_pool(self.pool, None);
            self.pipelines.iter().for_each(|&p| d.destroy_pipeline(p, None));
            d.destroy_pipeline_layout(self.layout, None);
            d.destroy_descriptor_set_layout(self.set_layout, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const IDENTITY: Pose34 = [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0]];
    const VSYNC: i64 = 11_111_111;

    fn kept(content: u64, vsync: i64, x: f32) -> Kept {
        let mut pose = IDENTITY;
        pose[0][3] = x;
        Kept { content, present_ns: vsync * VSYNC, pose }
    }

    #[test]
    fn a_half_rate_game_is_carried_on_by_half_its_interval() {
        let (ahead, pose) = extrapolate(&kept(1, 10, 0.0), &kept(2, 12, 0.02), 13 * VSYNC).unwrap();
        assert!((ahead - 0.5).abs() < 1e-3);
        assert!((pose[0][3] - 0.03).abs() < 1e-4);
    }

    #[test]
    fn frames_too_far_apart_or_out_of_order_are_not_used() {
        assert!(extrapolate(&kept(1, 10, 0.0), &kept(2, 30, 0.0), 31 * VSYNC).is_none());
        assert!(extrapolate(&kept(1, 10, 0.0), &kept(2, 12, 0.0), 12 * VSYNC).is_none());
        assert!(extrapolate(&kept(1, 12, 0.0), &kept(2, 12, 0.0), 13 * VSYNC).is_none());
        // A stalled game: the picture stops one interval on instead of drifting away.
        assert_eq!(extrapolate(&kept(1, 10, 0.0), &kept(2, 12, 0.0), 20 * VSYNC).unwrap().0, 1.0);
    }

    #[test]
    fn rotation_goes_from_the_current_head_to_the_previous() {
        // Current head turned left (about +Y) by 0.1 rad: straight ahead now was to the left.
        let (s, c) = 0.1f32.sin_cos();
        let turned = [[c, 0.0, s, 0.0], [0.0, 1.0, 0.0, 0.0], [-s, 0.0, c, 0.0]];
        let r = rotation_between(&IDENTITY, &turned);
        let ahead = [0.0, 0.0, -1.0];
        let x: f32 = (0..3).map(|j| r[0][j] * ahead[j]).sum();
        assert!((x + s).abs() < 1e-6);
    }
}
