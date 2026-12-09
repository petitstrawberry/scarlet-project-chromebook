//! Normalized SGFX validation and A618 lowering.

use alloc::vec::Vec;

use adreno_a6xx_layout::{DEPTH32_LAYER_ALIGNMENT, TILE_MODE_3, depth32_tile6_3_layout};
use adreno_a6xx_shader_pack::PipelineVariant;
use sgfx_core::ir::{
    AddressMode, BlendComponent, BlendFactor, BlendOp, BlendState, BufferUsage, CullMode,
    DepthLoadOp, DrawUniforms, Extent2D, FilterMode, FragmentProgram, IndexFormat, LoadOp,
    PixelRect, SamplerDesc, TextureFormat, TextureSampleMode, TextureUsage, Viewport,
};

use crate::emit::{DrawCall, DrawState, Emitter, IndexedDraw, Surface, color_encoding};
use crate::model::{
    Chip, CompileError, CompileInput, ImageMeta, ImageModifier, ObjectId, Operation, PipelineId,
    PipelineMeta, RelocatablePm4, ResourceKind, ResourceMeta,
};

type VertexAttributes = &'static [(u32, u32)];

// A6xx RB_MRT_BLEND_CONTROL, using the pinned Mesa register definitions.
// Color and alpha are independent. MIN/MAX ignore factors by SGFX contract.
pub(crate) fn blend_control(blend: BlendState) -> u32 {
    fn factor(factor: BlendFactor) -> u32 {
        match factor {
            BlendFactor::Zero => 0,
            BlendFactor::One => 1,
            BlendFactor::SourceColor => 4,
            BlendFactor::OneMinusSourceColor => 5,
            BlendFactor::SourceAlpha => 6,
            BlendFactor::OneMinusSourceAlpha => 7,
            BlendFactor::DestinationColor => 8,
            BlendFactor::OneMinusDestinationColor => 9,
            BlendFactor::DestinationAlpha => 10,
            BlendFactor::OneMinusDestinationAlpha => 11,
        }
    }
    fn component(c: BlendComponent) -> u32 {
        let op = match c.operation() {
            BlendOp::Add => 0,
            BlendOp::Subtract => 1,
            BlendOp::ReverseSubtract => 2,
            BlendOp::Min => 3,
            BlendOp::Max => 4,
        };
        let (src, dst) = if matches!(c.operation(), BlendOp::Min | BlendOp::Max) {
            (1, 1)
        } else {
            (factor(c.source_factor()), factor(c.destination_factor()))
        };
        src | (op << 5) | (dst << 8)
    }
    component(blend.color()) | (component(blend.alpha()) << 16)
}

#[derive(Clone, Copy)]
pub(crate) struct BufferBinding {
    pub(crate) object: ObjectId,
    pub(crate) offset: u64,
}

#[derive(Clone, Copy)]
pub(crate) struct IndexBinding {
    pub(crate) object: ObjectId,
    pub(crate) offset: u64,
    pub(crate) format: IndexFormat,
}

#[derive(Clone, Copy)]
pub(crate) struct PassState {
    pub(crate) target: ObjectId,
    pub(crate) area: PixelRect,
    pub(crate) depth: Option<ObjectId>,
}

pub(crate) struct State<'a> {
    #[cfg(feature = "programmable")]
    pub(crate) native: crate::emit::native::NativeState,
    pub(crate) pass: Option<PassState>,
    pub(crate) draw_batch_started: bool,
    pub(crate) pipeline: Option<&'a PipelineMeta>,
    pub(crate) vertex: Option<BufferBinding>,
    pub(crate) index: Option<IndexBinding>,
    pub(crate) texture: Option<ObjectId>,
    pub(crate) sampler: Option<SamplerDesc>,
    pub(crate) uniforms: Option<DrawUniforms>,
    pub(crate) scissor: Option<PixelRect>,
    pub(crate) viewport: Option<Viewport>,
}

impl State<'_> {
    fn new() -> Self {
        Self {
            #[cfg(feature = "programmable")]
            native: crate::emit::native::NativeState::default(),
            pass: None,
            draw_batch_started: false,
            pipeline: None,
            vertex: None,
            index: None,
            texture: None,
            sampler: None,
            uniforms: None,
            scissor: None,
            viewport: None,
        }
    }
}

/// Compile normalized SGFX operations into address-free A6xx PM4.
///
/// The returned artifact contains compiler-local symbolic references only.
/// It is intentionally not serialized for any kernel or userspace ABI.
pub fn compile(input: CompileInput<'_>) -> Result<RelocatablePm4, CompileError> {
    validate_tables(input)?;
    let mut emitter = Emitter::new(input.capabilities.max_pm4_words);
    let mut state = State::new();

    for operation in input.operations {
        #[cfg(feature = "programmable")]
        if crate::emit::native::compile_operation(&mut emitter, &mut state, input, operation)? {
            continue;
        }
        match operation {
            Operation::CopyBufferToBuffer {
                source,
                source_offset,
                destination,
                destination_offset,
                size,
            } => {
                require_outside_pass(&state)?;
                if source == destination
                    || *size == 0
                    || (source_offset | destination_offset | size) & 3 != 0
                {
                    return Err(CompileError::InvalidResource);
                }
                let src = find_resource(input.resources, *source)?;
                let dst = find_resource(input.resources, *destination)?;
                require_buffer_usage(src, BufferUsage::COPY_SRC)?;
                require_buffer_usage(dst, BufferUsage::COPY_DST)?;
                validate_range(src.size, *source_offset, *size)?;
                validate_range(dst.size, *destination_offset, *size)?;
                emitter.copy_buffer(
                    *source,
                    *source_offset,
                    *destination,
                    *destination_offset,
                    *size,
                )?;
            }
            Operation::ResourceBarrier => {
                require_outside_pass(&state)?;
                emitter.resource_barrier()?;
            }
            Operation::WriteBuffer {
                destination,
                offset,
                data,
            } => {
                require_outside_pass(&state)?;
                let resource = find_resource(input.resources, *destination)?;
                require_buffer_usage(resource, BufferUsage::COPY_DST)?;
                let size = u64::try_from(data.len()).map_err(|_| CompileError::Overflow)?;
                validate_range(resource.size, *offset, size)?;
                emitter.upload_buffer(*destination, *offset, size, data)?;
            }
            Operation::WriteTexture {
                destination,
                area,
                bytes_per_row,
                data,
            } => {
                require_outside_pass(&state)?;
                emit_texture_upload(
                    &mut emitter,
                    input.resources,
                    *destination,
                    *area,
                    *bytes_per_row,
                    data,
                    input.capabilities.max_linear_pitch,
                )?;
            }
            Operation::CopyTextureToTexture {
                source,
                source_rect,
                destination,
                destination_rect,
            } => {
                require_outside_pass(&state)?;
                if !source_rect.same_extent(*destination_rect) || source == destination {
                    return Err(CompileError::InvalidResource);
                }
                let source_resource = find_resource(input.resources, *source)?;
                let destination_resource = find_resource(input.resources, *destination)?;
                if !matches!(
                    (&source_resource.kind, &destination_resource.kind),
                    (ResourceKind::Image(src), ResourceKind::Image(dst)) if src.format == dst.format
                ) {
                    return Err(CompileError::InvalidResource);
                }
                let source_surface = require_target_surface(
                    source_resource,
                    TextureUsage::COPY_SRC,
                    input.capabilities.max_linear_pitch,
                )?;
                let destination_surface = require_target_surface(
                    destination_resource,
                    TextureUsage::COPY_DST,
                    input.capabilities.max_linear_pitch,
                )?;
                validate_rect(*source_rect, source_surface)?;
                validate_rect(*destination_rect, destination_surface)?;
                emitter.copy(
                    source_surface,
                    *source_rect,
                    destination_surface,
                    *destination_rect,
                )?;
            }
            Operation::BlitTexture {
                source,
                source_rect,
                destination,
                destination_rect,
                filter,
                flips,
            } => {
                require_outside_pass(&state)?;
                if source == destination {
                    return Err(CompileError::InvalidResource);
                }
                let src = require_image_surface(
                    find_resource(input.resources, *source)?,
                    TextureUsage::COPY_SRC,
                    input.capabilities.max_linear_pitch,
                )?;
                let dst = require_image_surface(
                    find_resource(input.resources, *destination)?,
                    TextureUsage::COPY_DST,
                    input.capabilities.max_linear_pitch,
                )?;
                let src_meta = find_resource(input.resources, *source)?;
                let dst_meta = find_resource(input.resources, *destination)?;
                let (ResourceKind::Image(src_image), ResourceKind::Image(dst_image)) =
                    (&src_meta.kind, &dst_meta.kind)
                else {
                    return Err(CompileError::InvalidResource);
                };
                if src_image.format != dst_image.format {
                    return Err(CompileError::InvalidResource);
                }
                validate_rect(*source_rect, src)?;
                validate_rect(*destination_rect, dst)?;
                emitter.blit(src, *source_rect, dst, *destination_rect, *filter, *flips)?;
            }
            Operation::BeginRenderPass(pass) => {
                if state.pass.is_some() {
                    return Err(CompileError::InvalidState);
                }
                let target_resource = find_resource(input.resources, pass.target)?;
                let target = require_target_surface(
                    target_resource,
                    TextureUsage::RENDER_ATTACHMENT,
                    input.capabilities.max_linear_pitch,
                )?;
                validate_rect(pass.area, target)?;
                let mut depth_clear = None;
                let depth = if let Some(depth) = pass.depth {
                    let depth_resource = find_resource(input.resources, depth.target)?;
                    let depth_target = require_depth_surface(
                        depth_resource,
                        target.width,
                        target.height,
                        input.capabilities.max_linear_pitch,
                    )?;
                    if let DepthLoadOp::Clear(value) = depth.load {
                        depth_clear = Some((depth_target, value));
                    }
                    Some(depth.target)
                } else {
                    None
                };
                match (pass.load, depth_clear) {
                    (LoadOp::Clear(color), Some((depth_target, value))) => {
                        emitter.clear_color_and_depth(
                            target,
                            depth_target,
                            pass.area,
                            color,
                            value,
                        )?;
                    }
                    (LoadOp::Clear(color), None) => emitter.clear(target, pass.area, color)?,
                    (_, Some((depth_target, value))) => {
                        emitter.clear_depth(depth_target, pass.area, value)?;
                    }
                    _ => {}
                }
                state.pass = Some(PassState {
                    target: pass.target,
                    area: pass.area,
                    depth,
                });
                state.draw_batch_started = false;
                state.pipeline = None;
                state.vertex = None;
                state.index = None;
                state.texture = None;
                state.sampler = None;
                state.uniforms = None;
                state.scissor = None;
                state.viewport = None;
            }
            Operation::EndRenderPass => {
                if state.pass.take().is_none() {
                    return Err(CompileError::InvalidState);
                }
                if state.draw_batch_started {
                    emitter.end_draw_batch()?;
                    state.draw_batch_started = false;
                }
                state.pipeline = None;
                state.vertex = None;
                state.index = None;
                state.texture = None;
                state.sampler = None;
                state.uniforms = None;
                state.scissor = None;
                state.viewport = None;
            }
            Operation::SetPipeline(id) => {
                require_inside_pass(&state)?;
                state.pipeline = Some(find_pipeline(input.pipelines, *id)?);
            }
            Operation::SetVertexBuffer { buffer, offset } => {
                require_inside_pass(&state)?;
                let resource = find_resource(input.resources, *buffer)?;
                require_buffer_usage(resource, BufferUsage::VERTEX)?;
                if *offset >= resource.size {
                    return Err(CompileError::OutOfBounds);
                }
                state.vertex = Some(BufferBinding {
                    object: *buffer,
                    offset: *offset,
                });
            }
            Operation::SetIndexBuffer {
                buffer,
                offset,
                format,
            } => {
                require_inside_pass(&state)?;
                let resource = find_resource(input.resources, *buffer)?;
                require_buffer_usage(resource, BufferUsage::INDEX)?;
                if *offset >= resource.size || *offset % format.byte_size() != 0 {
                    return Err(CompileError::OutOfBounds);
                }
                state.index = Some(IndexBinding {
                    object: *buffer,
                    offset: *offset,
                    format: *format,
                });
            }
            Operation::SetTexture(texture) => {
                require_inside_pass(&state)?;
                let resource = find_resource(input.resources, *texture)?;
                require_image_surface(
                    resource,
                    TextureUsage::SAMPLED,
                    input.capabilities.max_linear_pitch,
                )?;
                state.texture = Some(*texture);
            }
            Operation::SetSampler(sampler) => {
                require_inside_pass(&state)?;
                state.sampler = Some(*sampler);
            }
            Operation::SetUniforms(uniforms) => {
                require_inside_pass(&state)?;
                state.uniforms = Some(*uniforms);
            }
            Operation::SetViewport(viewport) => {
                let pass = require_inside_pass(&state)?;
                let target = require_target_surface(
                    find_resource(input.resources, pass.target)?,
                    TextureUsage::RENDER_ATTACHMENT,
                    input.capabilities.max_linear_pitch,
                )?;
                let extent = Extent2D::new(target.width, target.height)
                    .map_err(|_| CompileError::InvalidResource)?;
                if !viewport.is_within(extent) {
                    return Err(CompileError::OutOfBounds);
                }
                state.viewport = Some(*viewport);
            }
            Operation::SetScissor(scissor) => {
                let pass = require_inside_pass(&state)?;
                if scissor.is_some_and(|rect| !rect_within(rect, pass.area)) {
                    return Err(CompileError::OutOfBounds);
                }
                state.scissor = *scissor;
            }
            Operation::Draw {
                vertex_count,
                first_vertex,
            } => {
                begin_draw_batch_if_needed(&mut emitter, &mut state)?;
                emit_draw(
                    &mut emitter,
                    input,
                    &state,
                    DrawCall::NonIndexed {
                        vertex_count: *vertex_count,
                        first_vertex: *first_vertex,
                    },
                )?;
            }
            Operation::DrawIndexed {
                index_count,
                first_index,
                base_vertex,
            } => {
                begin_draw_batch_if_needed(&mut emitter, &mut state)?;
                emit_draw_indexed(
                    &mut emitter,
                    input,
                    &state,
                    *index_count,
                    *first_index,
                    *base_vertex,
                )?;
            }
            #[cfg(feature = "programmable")]
            _ => return Err(CompileError::InvalidState),
        }
    }

    #[cfg(feature = "programmable")]
    if state.native.compute_pass {
        return Err(CompileError::InvalidState);
    }
    if state.pass.is_some() {
        return Err(CompileError::InvalidState);
    }
    emitter.finish()
}

pub(crate) fn begin_draw_batch_if_needed(
    emitter: &mut Emitter,
    state: &mut State<'_>,
) -> Result<(), CompileError> {
    require_inside_pass(state)?;
    if !state.draw_batch_started {
        emitter.begin_draw_batch()?;
        state.draw_batch_started = true;
    } else {
        emitter.continue_draw_batch()?;
    }
    Ok(())
}

fn validate_tables(input: CompileInput<'_>) -> Result<(), CompileError> {
    if !matches!(input.capabilities.chip, Chip::A618)
        || input.capabilities.gmem_size == 0
        || input.capabilities.max_pm4_words == 0
        || input.capabilities.max_linear_pitch == 0
    {
        return Err(CompileError::InvalidResource);
    }
    for (index, resource) in input.resources.iter().enumerate() {
        if resource.size == 0
            || input.resources[..index]
                .iter()
                .any(|other| other.id == resource.id)
        {
            return Err(CompileError::InvalidIdentity);
        }
        if let ResourceKind::Image(image) = &resource.kind {
            validate_image_layout(resource.size, image, input.capabilities.max_linear_pitch)?;
        }
    }
    for (index, pipeline) in input.pipelines.iter().enumerate() {
        if input.pipelines[..index]
            .iter()
            .any(|other| other.id == pipeline.id)
        {
            return Err(CompileError::InvalidIdentity);
        }
        validate_pipeline_descriptor(pipeline)?;
    }
    Ok(())
}

pub(crate) fn find_resource(
    resources: &[ResourceMeta],
    id: ObjectId,
) -> Result<&ResourceMeta, CompileError> {
    resources
        .iter()
        .find(|resource| resource.id == id)
        .ok_or(CompileError::InvalidIdentity)
}

fn find_pipeline(
    pipelines: &[PipelineMeta],
    id: PipelineId,
) -> Result<&PipelineMeta, CompileError> {
    pipelines
        .iter()
        .find(|pipeline| pipeline.id == id)
        .ok_or(CompileError::InvalidIdentity)
}

pub(crate) fn require_buffer_usage(
    resource: &ResourceMeta,
    required: BufferUsage,
) -> Result<(), CompileError> {
    match resource.kind {
        ResourceKind::Buffer { usage } if usage.contains(required) => Ok(()),
        _ => Err(CompileError::InvalidResource),
    }
}

pub(crate) fn validate_image_layout(
    allocation_size: u64,
    image: &ImageMeta,
    max_pitch: u32,
) -> Result<(), CompileError> {
    if image.format == TextureFormat::Nv12 {
        if image.storage_format != TextureFormat::Nv12
            || image.planes.len() != 2
            || image.modifier != ImageModifier::Linear
            || image.texture.is_some()
            || image.conversion.is_none()
            || image.usage != TextureUsage::SAMPLED
            || image.extent.width() % 2 != 0
            || image.extent.height() % 2 != 0
        {
            return Err(CompileError::InvalidResource);
        }
        for (i, p) in image.planes.iter().enumerate() {
            let rows = if i == 0 {
                image.extent.height()
            } else {
                image.extent.height() / 2
            };
            if p.stride < image.extent.width()
                || p.stride > max_pitch
                || p.stride % 64 != 0
                || p.size != u64::from(p.stride) * u64::from(rows)
                || p.offset
                    .checked_add(p.size)
                    .is_none_or(|end| end > allocation_size)
            {
                return Err(CompileError::InvalidResource);
            }
        }
        if image.planes[0].offset != 0
            || image.planes[1].offset < image.planes[0].size
            || image.planes[1].offset % 4096 != 0
            || image.planes[1].stride != image.planes[0].stride
        {
            return Err(CompileError::InvalidResource);
        }
        return Ok(());
    }
    if image.planes.len() != 1 {
        return Err(CompileError::UnsupportedFeatureReason(
            "multiple image planes",
        ));
    }
    let plane = image.planes[0];
    if let Some(texture) = image.texture {
        if adreno_a6xx_layout::LinearTextureLayout::new_with_texel_bytes(
            image.extent.width(),
            image.extent.height(),
            texture.mip_levels,
            texture.array_layers,
            image
                .storage_format
                .bytes_per_pixel()
                .ok_or(CompileError::InvalidResource)?,
        ) != Some(texture)
            || image.modifier != ImageModifier::Linear
            || plane.offset != 0
            || plane.stride != texture.row_pitch
            || plane.size != texture.total_size
            || allocation_size < texture.total_size
        {
            return Err(CompileError::InvalidResource);
        }
    }
    let row_bytes = image
        .extent
        .width()
        .checked_mul(image.storage_format.bytes_per_pixel().ok_or(
            CompileError::UnsupportedFeatureReason("unknown storage pixel size"),
        )?)
        .ok_or(CompileError::Overflow)?;
    let required = match image.modifier {
        ImageModifier::Linear => {
            if image.storage_format == TextureFormat::Depth32Float {
                return Err(CompileError::UnsupportedFeatureReason("linear D32 image"));
            }
            if plane.stride < row_bytes || plane.stride > max_pitch || plane.stride & 63 != 0 {
                return Err(CompileError::InvalidResource);
            }
            u64::from(plane.stride)
                .checked_mul(u64::from(image.extent.height() - 1))
                .and_then(|bytes| bytes.checked_add(u64::from(row_bytes)))
                .ok_or(CompileError::Overflow)?
        }
        ImageModifier::A6xxTile6_3Depth | ImageModifier::A6xxTile6_3Color => {
            let expected = if image.modifier == ImageModifier::A6xxTile6_3Depth {
                TextureFormat::Depth32Float
            } else {
                TextureFormat::Bgra8Unorm
            };
            if image.storage_format != expected || plane.offset & (DEPTH32_LAYER_ALIGNMENT - 1) != 0
            {
                return Err(CompileError::InvalidResource);
            }
            let layout = depth32_tile6_3_layout(image.extent.width(), image.extent.height())
                .ok_or(CompileError::Overflow)?;
            if plane.stride != layout.row_pitch || plane.size != layout.layer_size {
                return Err(CompileError::InvalidResource);
            }
            layout.layer_size
        }
    };
    let plane_end = plane
        .offset
        .checked_add(plane.size)
        .ok_or(CompileError::Overflow)?;
    if plane.size < required || plane_end > allocation_size {
        return Err(CompileError::OutOfBounds);
    }
    Ok(())
}

pub(crate) fn require_image_surface(
    resource: &ResourceMeta,
    required: TextureUsage,
    max_pitch: u32,
) -> Result<Surface, CompileError> {
    let ResourceKind::Image(image) = &resource.kind else {
        return Err(CompileError::InvalidResource);
    };
    if !image.usage.contains(required)
        || !(image.storage_format == TextureFormat::Bgra8Unorm
            || (image.storage_format == TextureFormat::Nv12 && required == TextureUsage::SAMPLED))
        || !matches!(
            image.modifier,
            ImageModifier::Linear | ImageModifier::A6xxTile6_3Color
        )
        || (image.modifier == ImageModifier::A6xxTile6_3Color
            && (!matches!(
                image.format,
                TextureFormat::Bgra8Unorm | TextureFormat::Bgra8UnormSrgb
            ) || image.extent.width() < 64))
    {
        return Err(CompileError::InvalidResource);
    }
    validate_image_layout(resource.size, image, max_pitch)?;
    let plane = image.planes[0];
    Ok(Surface {
        nv12: image.conversion.map(|conversion| crate::emit::Nv12Surface {
            conversion,
            uv_offset: image.planes[1].offset,
            uv_size: image.planes[1].size,
        }),
        object: resource.id,
        plane_offset: plane.offset,
        plane_size: plane.size,
        width: image.extent.width(),
        height: image.extent.height(),
        stride: plane.stride,
        tile_mode: if image.modifier == ImageModifier::A6xxTile6_3Color {
            TILE_MODE_3
        } else {
            0
        },
        alpha_mask: image.format == TextureFormat::R8Unorm,
        rg_mask: image.format == TextureFormat::Rg8Unorm,
        srgb: color_encoding::srgb(image.format),
        mip_levels: image.texture.map_or(1, |t| t.mip_levels),
        array_pitch: image
            .texture
            .map_or(plane.size, |t| u64::from(t.layer_stride)),
    })
}

pub(crate) fn require_target_surface(
    resource: &ResourceMeta,
    required: TextureUsage,
    max_pitch: u32,
) -> Result<Surface, CompileError> {
    let ResourceKind::Image(image) = &resource.kind else {
        return Err(CompileError::InvalidResource);
    };
    if !color_encoding::fixed_target(image.format) {
        return Err(CompileError::InvalidResource);
    }
    require_image_surface(resource, required, max_pitch)
}

pub(crate) fn require_depth_surface(
    resource: &ResourceMeta,
    width: u32,
    height: u32,
    max_pitch: u32,
) -> Result<Surface, CompileError> {
    let ResourceKind::Image(image) = &resource.kind else {
        return Err(CompileError::InvalidResource);
    };
    if image.format != TextureFormat::Depth32Float
        || image.modifier != ImageModifier::A6xxTile6_3Depth
        || !image.usage.contains(TextureUsage::RENDER_ATTACHMENT)
        || image.extent.width() != width
        || image.extent.height() != height
    {
        return Err(CompileError::InvalidResource);
    }
    validate_image_layout(resource.size, image, max_pitch)?;
    let plane = image.planes[0];
    Ok(Surface {
        nv12: None,
        object: resource.id,
        plane_offset: plane.offset,
        plane_size: plane.size,
        width,
        height,
        stride: plane.stride,
        tile_mode: TILE_MODE_3,
        alpha_mask: false,
        rg_mask: false,
        srgb: false,
        mip_levels: 1,
        array_pitch: plane.size,
    })
}

pub(crate) fn validate_rect(rect: PixelRect, surface: Surface) -> Result<(), CompileError> {
    if rect
        .x()
        .checked_add(rect.width())
        .is_none_or(|end| end > surface.width)
        || rect
            .y()
            .checked_add(rect.height())
            .is_none_or(|end| end > surface.height)
        || rect.x() > 0x7fff
        || rect.y() > 0x7fff
        || rect.x() + rect.width() - 1 > 0x7fff
        || rect.y() + rect.height() - 1 > 0x7fff
    {
        return Err(CompileError::OutOfBounds);
    }
    Ok(())
}

pub(crate) fn validate_range(size: u64, offset: u64, length: u64) -> Result<(), CompileError> {
    if length == 0 || offset.checked_add(length).is_none_or(|end| end > size) {
        Err(CompileError::OutOfBounds)
    } else {
        Ok(())
    }
}

fn require_inside_pass(state: &State<'_>) -> Result<PassState, CompileError> {
    state.pass.ok_or(CompileError::InvalidState)
}

fn require_outside_pass(state: &State<'_>) -> Result<(), CompileError> {
    if state.pass.is_some() {
        Err(CompileError::InvalidState)
    } else {
        Ok(())
    }
}

fn require_draw_state<'a>(
    state: &State<'a>,
) -> Result<(PassState, &'a PipelineMeta, BufferBinding, DrawUniforms), CompileError> {
    Ok((
        state.pass.ok_or(CompileError::InvalidState)?,
        state.pipeline.ok_or(CompileError::InvalidState)?,
        state.vertex.ok_or(CompileError::InvalidState)?,
        state.uniforms.ok_or(CompileError::InvalidState)?,
    ))
}

fn emit_draw(
    emitter: &mut Emitter,
    input: CompileInput<'_>,
    state: &State<'_>,
    draw: DrawCall,
) -> Result<(), CompileError> {
    let (pass, pipeline, vertex, uniforms) = require_draw_state(state)?;
    let (vertex_size, draw_count) = match draw {
        DrawCall::NonIndexed {
            vertex_count,
            first_vertex,
        } => {
            let end_vertex = first_vertex
                .checked_add(vertex_count)
                .ok_or(CompileError::Overflow)?;
            (
                u64::from(end_vertex)
                    .checked_mul(u64::from(pipeline.descriptor.vertex_buffer().stride()))
                    .ok_or(CompileError::Overflow)?,
                vertex_count,
            )
        }
        DrawCall::Indexed(indexed) => (indexed.vertex_size, indexed.index_count),
    };
    if !topology_accepts_count(pipeline.descriptor.topology(), draw_count) {
        return Err(CompileError::UnsupportedFeatureReason(
            "invalid topology draw count",
        ));
    }
    let target_resource = find_resource(input.resources, pass.target)?;
    let target = require_target_surface(
        target_resource,
        TextureUsage::RENDER_ATTACHMENT,
        input.capabilities.max_linear_pitch,
    )?;
    if !matches!(&target_resource.kind,
        ResourceKind::Image(image) if image.format == pipeline.descriptor.target_format())
    {
        return Err(CompileError::InvalidResource);
    }
    validate_sample_state(input.resources, state, pipeline)?;
    let vertex_resource = find_resource(input.resources, vertex.object)?;
    require_buffer_usage(vertex_resource, BufferUsage::VERTEX)?;
    let stride = pipeline.descriptor.vertex_buffer().stride();
    validate_range(vertex_resource.size, vertex.offset, vertex_size)?;
    u32::try_from(vertex_size).map_err(|_| CompileError::OutOfBounds)?;
    if state
        .scissor
        .is_some_and(|scissor| !rect_within(scissor, pass.area))
    {
        return Err(CompileError::OutOfBounds);
    }
    let mut variant = pipeline_variant(&pipeline.descriptor)?;
    let attributes = draw_fixed_state(&pipeline.descriptor)?;
    let texture = match pipeline.descriptor.fragment() {
        FragmentProgram::Texture(_) | FragmentProgram::TextureVertexColor(_) => {
            let id = state.texture.ok_or(CompileError::InvalidState)?;
            let resource = find_resource(input.resources, id)?;
            Some(require_image_surface(
                resource,
                TextureUsage::SAMPLED,
                input.capabilities.max_linear_pitch,
            )?)
        }
        FragmentProgram::Solid | FragmentProgram::VertexColor => None,
    };
    if texture.is_some_and(|t| t.nv12.is_some()) {
        variant = match (stride, pipeline.descriptor.fragment()) {
            (16, FragmentProgram::Texture(_)) => PipelineVariant::Stride16Nv12,
            (24, FragmentProgram::Texture(_)) => PipelineVariant::Stride24Nv12,
            (40, FragmentProgram::TextureVertexColor(_)) => {
                PipelineVariant::Stride40Nv12VertexColor
            }
            _ => {
                return Err(CompileError::UnsupportedFeatureReason(
                    "NV12 pipeline layout",
                ));
            }
        };
    }
    let mut uniform_words = [0_u32; 32];
    if let Some(nv12) = texture.and_then(|t| t.nv12) {
        for (word, coefficient) in uniform_words[20..]
            .iter_mut()
            .zip(ycbcr_coefficients(nv12.conversion))
        {
            *word = coefficient.to_bits();
        }
    }
    for (destination, value) in uniform_words[..16]
        .iter_mut()
        .zip(uniforms.transform().columns())
    {
        *destination = value.to_bits();
    }
    for (destination, value) in uniform_words[16..20]
        .iter_mut()
        .zip(uniforms.color().components())
    {
        *destination = value.to_bits();
    }
    let raster = pipeline.descriptor.raster();
    let cull = match raster.cull_mode() {
        CullMode::None => 0,
        CullMode::Front => 1,
        CullMode::Back => 2,
    } | if raster.front_face() == sgfx_core::ir::FrontFace::Clockwise {
        4
    } else {
        0
    };
    let depth = match (pass.depth, pipeline.descriptor.depth_state()) {
        (Some(depth), Some(depth_state)) => {
            if depth_state.format() != TextureFormat::Depth32Float {
                return Err(CompileError::InvalidResource);
            }
            let resource = find_resource(input.resources, depth)?;
            Some(crate::emit::DepthDrawState {
                target: require_depth_surface(
                    resource,
                    target.width,
                    target.height,
                    input.capabilities.max_linear_pitch,
                )?,
                compare: depth_state.compare(),
                write_enabled: depth_state.write_enabled(),
            })
        }
        (None, Some(_)) => return Err(CompileError::InvalidState),
        (_, None) => None,
    };
    emitter.draw(DrawState {
        variant,
        topology: topology_word(pipeline.descriptor.topology()),
        target,
        area: pass.area,
        scissor: state.scissor.unwrap_or(pass.area),
        viewport: state.viewport.unwrap_or(
            Viewport::new(
                0.0,
                0.0,
                target.width as f32,
                target.height as f32,
                0.0,
                1.0,
            )
            .map_err(|_| CompileError::InvalidResource)?,
        ),
        vertex: vertex.object,
        vertex_offset: vertex.offset,
        vertex_size,
        stride,
        attributes,
        uniforms: uniform_words,
        texture,
        sampler: sampler_words(
            state.sampler.unwrap_or(SamplerDesc::new(
                FilterMode::Nearest,
                FilterMode::Nearest,
                AddressMode::ClampToEdge,
                AddressMode::ClampToEdge,
            )),
            texture.map_or(0, |t| t.mip_levels - 1),
        ),
        blend_enabled: pipeline.descriptor.blend() != BlendState::REPLACE,
        blend_control: blend_control(pipeline.descriptor.blend()),
        cull,
        depth,
        draw,
    })
}

fn emit_draw_indexed(
    emitter: &mut Emitter,
    input: CompileInput<'_>,
    state: &State<'_>,
    index_count: u32,
    first_index: u32,
    base_vertex: i32,
) -> Result<(), CompileError> {
    let (_, pipeline, vertex, _) = require_draw_state(state)?;
    let index = state.index.ok_or(CompileError::InvalidState)?;
    if base_vertex < 0 {
        // Without inspecting untrusted index contents, a negative base could
        // address bytes before the authorized VFD buffer base.  Keep the
        // initial A618 dialect safely bounded to non-negative base vertices.
        return Err(CompileError::UnsupportedFeatureReason(
            "negative base vertex",
        ));
    }
    let index_resource = find_resource(input.resources, index.object)?;
    require_buffer_usage(index_resource, BufferUsage::INDEX)?;
    let index_element_size = index.format.byte_size();
    let available_index_bytes = index_resource
        .size
        .checked_sub(index.offset)
        .ok_or(CompileError::OutOfBounds)?;
    let available_indices = available_index_bytes / index_element_size;
    let max_indices = u32::try_from(available_indices).map_err(|_| CompileError::OutOfBounds)?;
    let end_index = first_index
        .checked_add(index_count)
        .ok_or(CompileError::Overflow)?;
    if index_count == 0 || end_index > max_indices {
        return Err(CompileError::OutOfBounds);
    }
    let index_size = u64::from(max_indices)
        .checked_mul(index_element_size)
        .ok_or(CompileError::Overflow)?;

    let vertex_resource = find_resource(input.resources, vertex.object)?;
    require_buffer_usage(vertex_resource, BufferUsage::VERTEX)?;
    let vertex_size = vertex_resource
        .size
        .checked_sub(vertex.offset)
        .ok_or(CompileError::OutOfBounds)?;
    let stride = u64::from(pipeline.descriptor.vertex_buffer().stride());
    let base_vertex = u32::try_from(base_vertex)
        .map_err(|_| CompileError::UnsupportedFeatureReason("negative base vertex"))?;
    let minimum_vertex_bytes = u64::from(base_vertex)
        .checked_add(1)
        .and_then(|count| count.checked_mul(stride))
        .ok_or(CompileError::Overflow)?;
    if minimum_vertex_bytes > vertex_size {
        return Err(CompileError::OutOfBounds);
    }

    emit_draw(
        emitter,
        input,
        state,
        DrawCall::Indexed(IndexedDraw {
            index: index.object,
            index_offset: index.offset,
            index_size,
            format: index.format,
            index_count,
            first_index,
            base_vertex,
            max_indices,
            vertex_size,
        }),
    )
}

fn pipeline_variant(
    descriptor: &sgfx_core::ir::RenderPipelineDesc,
) -> Result<PipelineVariant, CompileError> {
    use FragmentProgram::*;
    use TextureSampleMode::*;
    Ok(
        match (descriptor.vertex_buffer().stride(), descriptor.fragment()) {
            (16, Solid) => PipelineVariant::Stride16Solid,
            (16, Texture(Rgba)) => PipelineVariant::Stride16TextureRgba,
            (16, Texture(AlphaMask)) => PipelineVariant::Stride16TextureAlphaMask,
            (40, Solid) => PipelineVariant::Stride40Solid,
            (40, VertexColor) => PipelineVariant::Stride40VertexColor,
            (40, TextureVertexColor(Rgba | AlphaMask)) => {
                // R8 mask descriptors force sampled RGB to one and retain the
                // logical mask in alpha. The canonical RGBA shader therefore
                // implements vertex-colored alpha-mask sampling exactly.
                PipelineVariant::Stride40TextureVertexColorRgba
            }
            (24, Solid) => PipelineVariant::Stride24Solid,
            (24, Texture(Rgba)) => PipelineVariant::Stride24TextureRgba,
            (24, Texture(RgbIgnoreAlpha)) => PipelineVariant::Stride24TextureRgbIgnoreAlpha,
            (24, Texture(AlphaMask)) => PipelineVariant::Stride24TextureAlphaMask,
            (28, VertexColor) => PipelineVariant::Stride28VertexColor,
            (32, Solid) => PipelineVariant::Stride32Solid,
            (32, VertexColor) => PipelineVariant::Stride32VertexColor,
            _ => {
                return Err(CompileError::UnsupportedFeatureReason(
                    "canonical shader variant",
                ));
            }
        },
    )
}

fn draw_fixed_state(
    descriptor: &sgfx_core::ir::RenderPipelineDesc,
) -> Result<VertexAttributes, CompileError> {
    const POS2: &[(u32, u32)] = &[(0x67, 0)];
    const POS2_UV2: &[(u32, u32)] = &[(0x67, 0), (0x67, 8)];
    const POS4: &[(u32, u32)] = &[(0x82, 0)];
    const POS4_UV2: &[(u32, u32)] = &[(0x82, 0), (0x67, 16)];
    const POS4_COLOR3: &[(u32, u32)] = &[(0x82, 0), (0x74, 16)];
    const POS4_COLOR4: &[(u32, u32)] = &[(0x82, 0), (0x82, 16)];
    const POS4_COLOR4_UV2: &[(u32, u32)] = &[(0x82, 0), (0x82, 16), (0x67, 32)];
    let attributes = match (descriptor.vertex_buffer().stride(), descriptor.fragment()) {
        (16, FragmentProgram::Solid) => POS2,
        (16, _) => POS2_UV2,
        (24, FragmentProgram::Solid)
        | (32, FragmentProgram::Solid)
        | (40, FragmentProgram::Solid) => POS4,
        (24, _) => POS4_UV2,
        (28, _) => POS4_COLOR3,
        (32, FragmentProgram::VertexColor) => POS4_COLOR4,
        (40, FragmentProgram::VertexColor) => POS4_COLOR4,
        (40, _) => POS4_COLOR4_UV2,
        _ => {
            return Err(CompileError::UnsupportedFeatureReason(
                "canonical vertex fetch",
            ));
        }
    };
    Ok(attributes)
}

/// Mesa 3f1b217b tu_sampler.cc and a6xx_descriptors.xml. Fast transparent
/// border color avoids an indirect border table fetch, including on A618.
pub(crate) fn sampler_words(sampler: SamplerDesc, last_mip: u32) -> [u32; 4] {
    let aniso = u32::from(sampler.anisotropy()).ilog2();
    let filter = |mode| match mode {
        FilterMode::Nearest => 0,
        FilterMode::Linear => {
            if aniso == 0 {
                1
            } else {
                2
            }
        }
    };
    let wrap = |mode| match mode {
        AddressMode::Repeat => 0,
        AddressMode::ClampToEdge => 1,
        AddressMode::MirrorRepeat => 2,
        AddressMode::ClampToBorder => 3,
    };
    let max = (last_mip as f32).min(4095.0 / 256.0);
    let min_lod = (sampler.min_lod().clamp(0.0, max) * 256.0) as u32;
    let max_lod = (sampler.max_lod().clamp(0.0, max) * 256.0) as u32;
    let border = sampler.address_u() == AddressMode::ClampToBorder
        || sampler.address_v() == AddressMode::ClampToBorder;
    // MIPFILTER_LINEAR_FAR disables mipmapping. Anisotropic sampling keeps
    // the normal LOD machinery even when the requested LOD range is zero.
    [
        u32::from(sampler.mip_filter() == FilterMode::Linear)
            | (filter(sampler.mag_filter()) << 1)
            | (filter(sampler.min_filter()) << 3)
            | (wrap(sampler.address_u()) << 5)
            | (wrap(sampler.address_v()) << 8)
            | (1 << 11)
            | (aniso << 14),
        (min_lod << 20) | (max_lod << 8) | if max_lod == 0 && aniso == 0 { 0x40 } else { 0 },
        (u32::from(border) << 4) | (u32::from(sampler.min_filter() == FilterMode::Linear) << 5),
        0,
    ]
}

fn validate_sample_state(
    resources: &[ResourceMeta],
    state: &State<'_>,
    pipeline: &PipelineMeta,
) -> Result<(), CompileError> {
    let fragment = pipeline.descriptor.fragment();
    let sample_mode = match fragment {
        FragmentProgram::Solid | FragmentProgram::VertexColor => return Ok(()),
        FragmentProgram::Texture(mode) | FragmentProgram::TextureVertexColor(mode) => mode,
    };
    let texture = state.texture.ok_or(CompileError::InvalidState)?;
    let sampler = state.sampler.ok_or(CompileError::InvalidState)?;
    if sampler.compare().is_some() {
        return Err(CompileError::UnsupportedFeatureReason("comparison sampler"));
    }
    let ResourceKind::Image(image) = &find_resource(resources, texture)?.kind else {
        return Err(CompileError::InvalidResource);
    };
    let format_matches = match sample_mode {
        TextureSampleMode::Rgba | TextureSampleMode::RgbIgnoreAlpha => matches!(
            image.format,
            TextureFormat::Bgra8Unorm
                | TextureFormat::Rgba8Unorm
                | TextureFormat::Bgra8UnormSrgb
                | TextureFormat::Rgba8UnormSrgb
                | TextureFormat::Nv12
        ),
        TextureSampleMode::AlphaMask => image.format == TextureFormat::R8Unorm,
    };
    if !format_matches
        || !matches!(
            image.storage_format,
            TextureFormat::Bgra8Unorm | TextureFormat::Nv12
        )
        || !image.usage.contains(TextureUsage::SAMPLED)
    {
        return Err(CompileError::InvalidResource);
    }
    Ok(())
}

fn emit_texture_upload(
    emitter: &mut Emitter,
    resources: &[ResourceMeta],
    destination: ObjectId,
    area: PixelRect,
    bytes_per_row: u32,
    data: &[u8],
    max_pitch: u32,
) -> Result<(), CompileError> {
    let resource = find_resource(resources, destination)?;
    let surface = require_image_surface(resource, TextureUsage::COPY_DST, max_pitch)?;
    if surface.tile_mode != 0 {
        return Err(CompileError::UnsupportedFeatureReason(
            "tiled color upload requires GPU staging",
        ));
    }
    validate_rect(area, surface)?;
    let ResourceKind::Image(image) = &resource.kind else {
        return Err(CompileError::InvalidResource);
    };
    let logical_row_size = area
        .width()
        .checked_mul(image.format.bytes_per_pixel().ok_or(
            CompileError::UnsupportedFeatureReason("unknown upload pixel size"),
        )?)
        .ok_or(CompileError::Overflow)?;
    if bytes_per_row < logical_row_size {
        return Err(CompileError::OutOfBounds);
    }
    let required_data = u64::from(bytes_per_row)
        .checked_mul(u64::from(area.height() - 1))
        .and_then(|bytes| bytes.checked_add(u64::from(logical_row_size)))
        .ok_or(CompileError::Overflow)?;
    if required_data > data.len() as u64 {
        return Err(CompileError::OutOfBounds);
    }
    let row_bytes = (area.width() as usize)
        .checked_mul(4)
        .ok_or(CompileError::Overflow)?;
    let total_bytes = row_bytes
        .checked_mul(area.height() as usize)
        .ok_or(CompileError::Overflow)?;
    if image.storage_format != TextureFormat::Bgra8Unorm {
        return Err(CompileError::UnsupportedFeatureReason(
            "upload storage format",
        ));
    }
    let mut pixels = Vec::new();
    pixels
        .try_reserve_exact(total_bytes)
        .map_err(|_| CompileError::OutOfMemory)?;
    for row in 0..area.height() as usize {
        let start = row * bytes_per_row as usize;
        let source = &data[start..start + logical_row_size as usize];
        match image.format {
            TextureFormat::Bgra8Unorm | TextureFormat::Bgra8UnormSrgb => {
                pixels.extend_from_slice(source)
            }
            TextureFormat::Rgba8Unorm | TextureFormat::Rgba8UnormSrgb => {
                for pixel in source.chunks_exact(4) {
                    pixels.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
                }
            }
            TextureFormat::R8Unorm => {
                for &alpha in source {
                    pixels.extend_from_slice(&[0, 0, 0, alpha]);
                }
            }
            TextureFormat::Rg8Unorm => {
                for pixel in source.chunks_exact(2) {
                    pixels.extend_from_slice(&[0, pixel[1], pixel[0], 255]);
                }
            }
            _ => {
                return Err(CompileError::UnsupportedFeatureReason(
                    "upload logical format",
                ));
            }
        }
    }
    let destination_offset = surface
        .plane_offset
        .checked_add(u64::from(area.y()) * u64::from(surface.stride))
        .and_then(|offset| offset.checked_add(u64::from(area.x()) * 4))
        .ok_or(CompileError::Overflow)?;
    emitter.upload_rows(
        destination,
        destination_offset,
        surface.stride,
        row_bytes,
        pixels,
    )
}

fn validate_pipeline_descriptor(pipeline: &PipelineMeta) -> Result<(), CompileError> {
    validate_fixed_descriptor(&pipeline.descriptor)
}
fn validate_fixed_descriptor(
    descriptor: &sgfx_core::ir::RenderPipelineDesc,
) -> Result<(), CompileError> {
    use sgfx_core::ir::{FrontFace, TextureSampleMode, VertexFormat};
    if !color_encoding::fixed_target(descriptor.target_format())
        || descriptor
            .depth_state()
            .is_some_and(|depth| depth.format() != TextureFormat::Depth32Float)
        || !matches!(descriptor.vertex_buffer().stride(), 16 | 24 | 28 | 32 | 40)
    {
        return Err(CompileError::UnsupportedFeatureReason(
            "pipeline format/topology/depth/stride",
        ));
    }
    let attributes = descriptor.vertex_buffer().attributes();
    let find = |location| {
        attributes
            .iter()
            .find(|attribute| attribute.location() == location)
            .map(|attribute| (attribute.format(), attribute.offset()))
    };
    let layout_ok = match (descriptor.vertex_buffer().stride(), descriptor.fragment()) {
        (16, FragmentProgram::Solid) => find(0) == Some((VertexFormat::Float32x2, 0)),
        (16, FragmentProgram::Texture(TextureSampleMode::Rgba | TextureSampleMode::AlphaMask)) => {
            find(0) == Some((VertexFormat::Float32x2, 0))
                && find(1) == Some((VertexFormat::Float32x2, 8))
        }
        (40, FragmentProgram::Solid) => find(0) == Some((VertexFormat::Float32x4, 0)),
        (40, FragmentProgram::VertexColor) => {
            find(0) == Some((VertexFormat::Float32x4, 0))
                && find(1) == Some((VertexFormat::Float32x4, 16))
        }
        (
            40,
            FragmentProgram::TextureVertexColor(
                TextureSampleMode::Rgba | TextureSampleMode::AlphaMask,
            ),
        ) => {
            find(0) == Some((VertexFormat::Float32x4, 0))
                && find(1) == Some((VertexFormat::Float32x4, 16))
                && find(2) == Some((VertexFormat::Float32x2, 32))
        }
        (24, FragmentProgram::Solid) => find(0) == Some((VertexFormat::Float32x4, 0)),
        (
            24,
            FragmentProgram::Texture(
                TextureSampleMode::Rgba
                | TextureSampleMode::RgbIgnoreAlpha
                | TextureSampleMode::AlphaMask,
            ),
        ) => {
            find(0) == Some((VertexFormat::Float32x4, 0))
                && find(1) == Some((VertexFormat::Float32x2, 16))
        }
        (28, FragmentProgram::VertexColor) => {
            find(0) == Some((VertexFormat::Float32x4, 0))
                && find(1) == Some((VertexFormat::Float32x3, 16))
        }
        (32, FragmentProgram::Solid) => find(0) == Some((VertexFormat::Float32x4, 0)),
        (32, FragmentProgram::VertexColor) => {
            find(0) == Some((VertexFormat::Float32x4, 0))
                && find(1) == Some((VertexFormat::Float32x4, 16))
        }
        _ => false,
    };
    let fixed_state_ok = match descriptor.vertex_buffer().stride() {
        16 | 24 | 32 => {
            descriptor.raster().cull_mode() == CullMode::None
                && descriptor.raster().front_face() == FrontFace::CounterClockwise
        }
        40 => {
            matches!(
                descriptor.raster().cull_mode(),
                CullMode::None | CullMode::Back
            ) && descriptor.raster().front_face() == FrontFace::CounterClockwise
        }
        28 => true,
        _ => false,
    };
    if layout_ok && fixed_state_ok {
        Ok(())
    } else {
        Err(CompileError::UnsupportedFeatureReason(
            "pipeline attributes/blend/raster",
        ))
    }
}

pub(crate) fn rect_within(inner: PixelRect, outer: PixelRect) -> bool {
    inner.x() >= outer.x()
        && inner.y() >= outer.y()
        && inner.x() + inner.width() <= outer.x() + outer.width()
        && inner.y() + inner.height() <= outer.y() + outer.height()
}

/// Rows mapping normalized Y/Cb/Cr samples into RGB, with offset in W.
pub fn ycbcr_coefficients(c: sgfx_core::ir::YcbcrConversion) -> [f32; 12] {
    use sgfx_core::ir::{YcbcrMatrix, YcbcrRange};
    let (kr, kb): (f32, f32) = match c.matrix {
        YcbcrMatrix::Bt601 => (0.299, 0.114),
        YcbcrMatrix::Bt709 => (0.2126, 0.0722),
    };
    let (ys, cs, yo) = match c.range {
        YcbcrRange::Limited => (255.0 / 219.0, 255.0 / 224.0, 16.0 / 255.0),
        YcbcrRange::Full => (1.0, 1.0, 0.0),
    };
    let rv = 2.0 * (1.0 - kr) * cs;
    let bu = 2.0 * (1.0 - kb) * cs;
    let gu = -2.0 * kb * (1.0 - kb) / (1.0 - kr - kb) * cs;
    let gv = -2.0 * kr * (1.0 - kr) / (1.0 - kr - kb) * cs;
    let co = 128.0 / 255.0;
    [
        ys,
        0.0,
        rv,
        -ys * yo - rv * co,
        ys,
        gu,
        gv,
        -ys * yo - (gu + gv) * co,
        ys,
        bu,
        0.0,
        -ys * yo - bu * co,
    ]
}

#[cfg(test)]
mod nv12_tests {
    use super::ycbcr_coefficients;
    use sgfx_core::ir::{ChromaLocation, YcbcrConversion, YcbcrMatrix, YcbcrRange};
    #[test]
    fn neutral_black_and_white_respect_matrix_and_range() {
        for matrix in [YcbcrMatrix::Bt601, YcbcrMatrix::Bt709] {
            for range in [YcbcrRange::Limited, YcbcrRange::Full] {
                let rows = ycbcr_coefficients(YcbcrConversion {
                    matrix,
                    range,
                    chroma_x: ChromaLocation::Cosited,
                    chroma_y: ChromaLocation::Midpoint,
                });
                let (black, white) = if range == YcbcrRange::Limited {
                    (16.0 / 255.0, 235.0 / 255.0)
                } else {
                    (0.0, 1.0)
                };
                for row in rows.chunks_exact(4) {
                    let rgb = |y| row[0] * y + (row[1] + row[2]) * (128.0 / 255.0) + row[3];
                    assert!(rgb(black).abs() < 0.000001);
                    assert!((rgb(white) - 1.0).abs() < 0.000001);
                }
            }
        }
    }
}

#[cfg(test)]
mod sampler_tests {
    use super::*;
    #[test]
    fn native_sampler_matches_mesa_descriptor_fields() {
        let desc = SamplerDesc::new(
            FilterMode::Linear,
            FilterMode::Linear,
            AddressMode::Repeat,
            AddressMode::MirrorRepeat,
        )
        .with_anisotropy(16)
        .unwrap();
        assert_eq!(sampler_words(desc, 0), [0x10a14, 0, 0x20, 0]);
        let desc = SamplerDesc::new(
            FilterMode::Nearest,
            FilterMode::Linear,
            AddressMode::Repeat,
            AddressMode::MirrorRepeat,
        );
        assert_eq!(sampler_words(desc, 0), [0xa02, 0x40, 0, 0]);
        let desc = SamplerDesc::new(
            FilterMode::Nearest,
            FilterMode::Nearest,
            AddressMode::ClampToBorder,
            AddressMode::ClampToEdge,
        )
        .with_mip_filter(FilterMode::Linear, 1.5, 6.0)
        .unwrap();
        assert_eq!(sampler_words(desc, 8), [0x961, 0x1806_0000, 0x10, 0]);
        assert_eq!(sampler_words(desc, 0), [0x961, 0x40, 0x10, 0]);
    }
}

pub(crate) fn topology_word(t: sgfx_core::ir::PrimitiveTopology) -> u32 {
    use sgfx_core::ir::PrimitiveTopology::*;
    match t {
        TriangleList => 4,
        TriangleStrip => 6,
        TriangleFan => 5,
        LineList => 2,
        LineStrip => 3,
        PointList => 9,
    }
}
pub(crate) fn topology_accepts_count(t: sgfx_core::ir::PrimitiveTopology, n: u32) -> bool {
    use sgfx_core::ir::PrimitiveTopology::*;
    match t {
        TriangleList => n > 0 && n % 3 == 0,
        TriangleStrip | TriangleFan => n >= 3,
        LineList => n > 0 && n % 2 == 0,
        LineStrip => n >= 2,
        PointList => n > 0,
    }
}

/// Whether the canonical fixed shader pack implements this exact descriptor.
/// False selects real generated native code; it never relaxes pack identity.
pub fn canonical_fixed_descriptor_supported(
    descriptor: &sgfx_core::ir::RenderPipelineDesc,
) -> bool {
    validate_fixed_descriptor(descriptor).is_ok()
}
