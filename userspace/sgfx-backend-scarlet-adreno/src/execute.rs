//! Full SGFX command normalization and A6xx queue submission.

use alloc::{borrow::Cow, vec::Vec};

use gpu_raw::GpuImageBgraRect;
use sgfx_codegen_adreno_a6xx as codegen;

#[cfg(test)]
use crate::preparation::MAX_TEXTURED_DRAWS_PER_SUBMIT;
use crate::preparation::split_submission_operations;
use crate::resource::ContextResources;
use crate::wire::BoundObject;
use crate::{ContextInner, IrSubmitError, UnsupportedIrFeature, ir, wire};

const IMAGE_OBJECT_BASE: u32 = 1;
const BUFFER_OBJECT_BASE: u32 = 1 << 16;
const PIPELINE_OBJECT_BASE: u32 = 1 << 24;
// A canonical A618 draw expands to several hundred PM4 words.  The A618 queue
// advertises a 2 MiB transport so the production 512-item ScarletUI workload
// remains one render pass instead of forcing repeated full-surface load/store
// retirements. This is only the optimistic limit: the submission path bisects
// any unusually resource-heavy chunk whose exact wire encoding exceeds the
// negotiated ABI limit.
#[cfg(test)]
const MAX_DRAWS_PER_SUBMIT: usize = 512;

#[derive(Clone, Copy)]
struct GeneratedProgress {
    offset: u64,
    expected: u32,
}

impl ContextResources {
    pub(crate) fn normalize_render_pass<'data>(
        &mut self,
        pass: ir::RenderPassDesc<'_>,
        resources: &mut Vec<codegen::ResourceMeta>,
        bindings: &mut Vec<BoundObject>,
    ) -> Result<codegen::Operation<'data>, IrSubmitError> {
        let format = self.resources.texture(pass.target())?.format();
        let extended = pass.color_attachments().count() > 1
            || matches!(
                format,
                ir::TextureFormat::Rgba16Float | ir::TextureFormat::Rgba32Float
            );
        #[cfg(not(feature = "programmable"))]
        if extended {
            return Err(IrSubmitError::Unsupported(
                UnsupportedIrFeature::ProgrammableExecution,
            ));
        }
        let depth = if let Some(depth) = pass.depth_attachment() {
            Some(codegen::DepthAttachment {
                target: self.ensure_image(depth.target(), resources, bindings)?,
                load: depth.load(),
                store: depth.store(),
            })
        } else {
            None
        };
        #[cfg(feature = "programmable")]
        if extended {
            let mut colors = Vec::new();
            for color in pass.color_attachments() {
                colors.push(codegen::NativeColorAttachment {
                    target: self.ensure_image_subresource(
                        color.target(),
                        0,
                        0,
                        resources,
                        bindings,
                    )?,
                    load: color.load(),
                    store: color.store(),
                });
            }
            return Ok(codegen::Operation::BeginNativeRenderPass(
                codegen::NativeRenderPass {
                    colors,
                    area: pass.area(),
                    depth,
                },
            ));
        }
        Ok(codegen::Operation::BeginRenderPass(codegen::RenderPass {
            target: self.ensure_image_subresource(pass.target(), 0, 0, resources, bindings)?,
            area: pass.area(),
            load: pass.load(),
            store: pass.store(),
            depth,
        }))
    }

    pub(crate) fn execute<'r, 'data>(
        &mut self,
        context: &ContextInner,
        queue: &gpu_raw::GpuQueue,
        commands: &ir::CommandBuffer<'r, 'data>,
    ) -> Result<(), IrSubmitError> {
        validate_fixed_command_subset(commands)?;
        self.drain_async()?;
        if context.raw.as_handle().as_raw() != self.context_id() {
            return Err(IrSubmitError::ContextMismatch);
        }
        if !core::ptr::eq(commands.resources(), self.resources.as_ref()) {
            return Err(IrSubmitError::ResourceTableMismatch);
        }

        let publication = self.prepare_buffer_publication(commands)?;
        let execution = (|| {
            let mut resources = Vec::new();
            let mut pipelines = Vec::new();
            let mut operations = Vec::new();
            let mut external_bindings = Vec::new();
            resources
                .try_reserve(commands.commands().len())
                .map_err(|_| IrSubmitError::OutOfMemory)?;
            operations
                .try_reserve(commands.commands().len())
                .map_err(|_| IrSubmitError::OutOfMemory)?;
            external_bindings
                .try_reserve(commands.commands().len())
                .map_err(|_| IrSubmitError::OutOfMemory)?;

            for command in commands.commands() {
                match command {
                    ir::Command::CopyBufferToBuffer {
                        source,
                        source_offset,
                        destination,
                        destination_offset,
                        size,
                    } => {
                        let source =
                            self.ensure_buffer(*source, &mut resources, &mut external_bindings)?;
                        let destination = self.ensure_buffer(
                            *destination,
                            &mut resources,
                            &mut external_bindings,
                        )?;
                        operations.push(codegen::Operation::CopyBufferToBuffer {
                            source,
                            source_offset: *source_offset,
                            destination,
                            destination_offset: *destination_offset,
                            size: *size,
                        });
                    }
                    ir::Command::WriteBuffer {
                        buffer,
                        offset,
                        data,
                    } => {
                        // Every A618 SGFX buffer is CPU-visible and mapped into
                        // the GPU SMMU domain with the coherent attribute. Drain
                        // earlier GPU work to preserve IR ordering, then update the
                        // retained shared mapping directly. Encoding CP_MEMCPY for
                        // dynamic UI data duplicated the host copy and generated
                        // thousands of relocation/authority records per frame.
                        self.submit_operations(
                            context,
                            queue,
                            &mut resources,
                            &mut pipelines,
                            &mut operations,
                            &mut external_bindings,
                        )?;
                        self.write_buffer(*buffer, *offset, data)?;
                    }
                    ir::Command::WriteTexture { texture, write } => {
                        let descriptor = self.resources.texture(*texture)?;
                        require_texture_upload_format(descriptor.format())?;
                        if descriptor.mip_level_count() > 1
                            || descriptor.array_layer_count() > 1
                            || matches!(
                                descriptor.format(),
                                ir::TextureFormat::Depth32Float
                                    | ir::TextureFormat::Rgba16Float
                                    | ir::TextureFormat::Rgba32Float
                            )
                        {
                            let destination = self.ensure_image_subresource(
                                *texture,
                                write.mip_level(),
                                write.array_layer(),
                                &mut resources,
                                &mut external_bindings,
                            )?;
                            operations.push(codegen::Operation::WriteTexture {
                                destination,
                                area: write.destination(),
                                bytes_per_row: write.bytes_per_row(),
                                data: write.data(),
                            });
                        } else {
                            self.ensure_image(*texture, &mut resources, &mut external_bindings)?;
                            self.submit_operations(
                                context,
                                queue,
                                &mut resources,
                                &mut pipelines,
                                &mut operations,
                                &mut external_bindings,
                            )?;
                            self.upload_texture_bgra(context, *texture, *write)?;
                        }
                    }
                    ir::Command::BlitTexture {
                        source,
                        source_mip,
                        destination,
                        destination_mip,
                        source_rect,
                        destination_rect,
                        filter,
                        flips,
                    } => {
                        let source = self.ensure_image_subresource(
                            *source,
                            *source_mip,
                            0,
                            &mut resources,
                            &mut external_bindings,
                        )?;
                        let destination = self.ensure_image_subresource(
                            *destination,
                            *destination_mip,
                            0,
                            &mut resources,
                            &mut external_bindings,
                        )?;
                        operations.push(codegen::Operation::BlitTexture {
                            source,
                            destination,
                            source_rect: *source_rect,
                            destination_rect: *destination_rect,
                            filter: *filter,
                            flips: *flips,
                        });
                    }
                    // Flush both CCUs and order CP writes, including global
                    // barriers introduced by the current SGFX wire format.
                    ir::Command::ResourceBarrier(_) => {
                        operations.push(codegen::Operation::ResourceBarrier)
                    }
                    ir::Command::CopyTextureToTexture {
                        source,
                        source_rect,
                        destination,
                        destination_rect,
                    } => {
                        let source = self.ensure_image_subresource(
                            *source,
                            0,
                            0,
                            &mut resources,
                            &mut external_bindings,
                        )?;
                        let destination = self.ensure_image_subresource(
                            *destination,
                            0,
                            0,
                            &mut resources,
                            &mut external_bindings,
                        )?;
                        operations.push(codegen::Operation::CopyTextureToTexture {
                            source,
                            source_rect: *source_rect,
                            destination,
                            destination_rect: *destination_rect,
                        });
                    }
                    ir::Command::BeginRenderPass(pass) => {
                        operations.push(self.normalize_render_pass(
                            *pass,
                            &mut resources,
                            &mut external_bindings,
                        )?);
                    }
                    ir::Command::EndRenderPass => {
                        operations.push(codegen::Operation::EndRenderPass)
                    }
                    ir::Command::SetPipeline(pipeline) => {
                        let pipeline = self.ensure_pipeline(*pipeline, &mut pipelines)?;
                        operations.push(codegen::Operation::SetPipeline(pipeline));
                    }
                    ir::Command::SetVertexBuffer { buffer, offset } => {
                        let buffer =
                            self.ensure_buffer(*buffer, &mut resources, &mut external_bindings)?;
                        operations.push(codegen::Operation::SetVertexBuffer {
                            buffer,
                            offset: *offset,
                        });
                    }
                    ir::Command::SetIndexBuffer {
                        buffer,
                        offset,
                        format,
                    } => {
                        let buffer =
                            self.ensure_buffer(*buffer, &mut resources, &mut external_bindings)?;
                        operations.push(codegen::Operation::SetIndexBuffer {
                            buffer,
                            offset: *offset,
                            format: *format,
                        });
                    }
                    ir::Command::SetTexture(texture) => {
                        let texture =
                            self.ensure_image(*texture, &mut resources, &mut external_bindings)?;
                        operations.push(codegen::Operation::SetTexture(texture));
                    }
                    ir::Command::SetSampler(sampler) => {
                        let descriptor = self.resources.sampler(*sampler)?;
                        operations.push(codegen::Operation::SetSampler(descriptor));
                    }
                    ir::Command::SetUniforms(uniforms) => {
                        operations.push(codegen::Operation::SetUniforms(*uniforms));
                    }
                    ir::Command::SetViewport(viewport) => {
                        operations.push(codegen::Operation::SetViewport(*viewport));
                    }
                    ir::Command::SetScissor(scissor) => {
                        operations.push(codegen::Operation::SetScissor(*scissor));
                    }
                    ir::Command::Draw {
                        vertex_count,
                        first_vertex,
                    } => operations.push(codegen::Operation::Draw {
                        vertex_count: *vertex_count,
                        first_vertex: *first_vertex,
                    }),
                    ir::Command::DrawIndexed {
                        index_count,
                        first_index,
                        base_vertex,
                    } => operations.push(codegen::Operation::DrawIndexed {
                        index_count: *index_count,
                        first_index: *first_index,
                        base_vertex: *base_vertex,
                    }),
                    // Keep the published fixed-only 1.0 core and development
                    // programmable IR compatible with the same explicit rejection.
                    #[allow(unreachable_patterns)]
                    _ => {
                        #[cfg(feature = "programmable")]
                        operations.push(self.programmable_operation(
                            command,
                            &mut resources,
                            &mut external_bindings,
                        )?);
                        #[cfg(not(feature = "programmable"))]
                        return Err(IrSubmitError::Unsupported(
                            UnsupportedIrFeature::ProgrammableExecution,
                        ));
                    }
                }
            }

            self.submit_operations(
                context,
                queue,
                &mut resources,
                &mut pipelines,
                &mut operations,
                &mut external_bindings,
            )
        })();
        self.finish_buffer_execution(publication, execution)
    }

    fn submit_operations<'data>(
        &mut self,
        context: &ContextInner,
        queue: &gpu_raw::GpuQueue,
        resources: &mut Vec<codegen::ResourceMeta>,
        pipelines: &mut Vec<codegen::PipelineMeta>,
        operations: &mut Vec<codegen::Operation<'data>>,
        external_bindings: &mut Vec<BoundObject>,
    ) -> Result<(), IrSubmitError> {
        if operations.is_empty() {
            return Ok(());
        }
        #[cfg(feature = "programmable")]
        {
            self.lower_programmable_nv12(resources, external_bindings, operations)?;
            self.lower_fixed(pipelines, resources, external_bindings, operations)?;
        }
        let chunks = crate::preparation::split_async_operations(operations)?;
        let mut pending = Vec::new();
        pending
            .try_reserve_exact(chunks.len())
            .map_err(|_| IrSubmitError::OutOfMemory)?;
        pending.extend(chunks.into_iter().rev());
        while let Some(chunk) = pending.pop() {
            let result = self.submit_one(
                context,
                queue,
                resources,
                pipelines,
                &chunk,
                external_bindings,
            );
            match result {
                Ok(()) => {}
                Err(
                    error @ IrSubmitError::SubmitWire(adreno_a6xx_submit_wire::Error::InvalidSize),
                ) => {
                    let draw_count = chunk
                        .iter()
                        .filter(|operation| crate::preparation::is_draw(operation))
                        .count();
                    if draw_count <= 1 {
                        return Err(error);
                    }
                    let retry_limit = (draw_count / 2).max(1);
                    let retry = split_submission_operations(&chunk, retry_limit)?;
                    if retry.len() <= 1 {
                        return Err(error);
                    }
                    pending
                        .try_reserve(retry.len())
                        .map_err(|_| IrSubmitError::OutOfMemory)?;
                    pending.extend(retry.into_iter().rev());
                }
                Err(error) => return Err(error),
            }
        }
        operations.clear();
        Ok(())
    }

    fn submit_one<'data>(
        &mut self,
        context: &ContextInner,
        queue: &gpu_raw::GpuQueue,
        resources: &[codegen::ResourceMeta],
        pipelines: &[codegen::PipelineMeta],
        operations: &[codegen::Operation<'data>],
        external_bindings: &[BoundObject],
    ) -> Result<(), IrSubmitError> {
        let compiled = codegen::compile(codegen::CompileInput {
            capabilities: context.device.codegen_capabilities,
            resources,
            pipelines,
            operations,
        })?;
        let mut bindings = Vec::new();
        bindings
            .try_reserve_exact(external_bindings.len())
            .map_err(|_| IrSubmitError::OutOfMemory)?;
        bindings.extend_from_slice(external_bindings);
        let progress = self.materialize_generated(&compiled, &mut bindings)?;
        let payload = wire::encode(&compiled, &bindings)?;
        let result = queue.submit(&payload);
        if let Err(error) = result {
            if let Some(progress) = progress {
                match self.read_scratch_u32(progress.offset) {
                    Ok(actual) => std::println!(
                        "[a618-userspace] CCU event progress actual={:#x} expected={:#x}",
                        actual,
                        progress.expected,
                    ),
                    Err(_) => std::println!(
                        "[a618-userspace] CCU event progress unavailable expected={:#x}",
                        progress.expected,
                    ),
                }
            }
            return Err(error.into());
        }
        Ok(())
    }

    fn upload_texture_bgra(
        &mut self,
        context: &ContextInner,
        reference: ir::TextureRef<'_>,
        write: ir::TextureWrite<'_>,
    ) -> Result<(), IrSubmitError> {
        let descriptor = self.resources.texture(reference)?;
        let image = self.texture(reference)?;
        let upload = prepare_bgra_upload(descriptor.format(), write)?;
        let area = write.destination();
        context.raw.upload_image_bgra(
            &image.raw,
            upload.pixels.as_ref(),
            upload.bytes_per_row,
            GpuImageBgraRect::new(area.x(), area.y(), area.width(), area.height()),
        )?;
        Ok(())
    }

    /// Materialize a checked mip/layer as a bounded view of the same allocation.
    /// Compiler identities remain distinct while native authority stays attached
    /// to the original image and its canonical subresource byte range.
    pub(crate) fn ensure_image_subresource(
        &mut self,
        reference: ir::TextureRef<'_>,
        mip_level: u32,
        array_layer: u32,
        metadata: &mut Vec<codegen::ResourceMeta>,
        bindings: &mut Vec<BoundObject>,
    ) -> Result<codegen::ObjectId, IrSubmitError> {
        let descriptor = self.resources.texture(reference)?;
        let extent = descriptor.mip_extent(mip_level)?;
        if array_layer >= descriptor.array_layer_count() {
            return Err(ir::Error::OutOfBounds.into());
        }
        let base = self.ensure_image(reference, metadata, bindings)?;
        let mut resource = metadata
            .iter()
            .find(|r| r.id == base)
            .ok_or(IrSubmitError::ResourceTableMismatch)?
            .clone();
        let codegen::ResourceKind::Image(ref mut image) = resource.kind else {
            return Err(IrSubmitError::ResourceTableMismatch);
        };
        let Some(texture) = image.texture else {
            return Ok(base);
        };
        let sub = texture
            .subresource(mip_level, array_layer)
            .ok_or(ir::Error::OutOfBounds)?;
        let base_binding = *bindings
            .iter()
            .find(|b| b.object == codegen::ObjectRef::External(base))
            .ok_or(IrSubmitError::ResourceTableMismatch)?;
        let id = codegen::ObjectId::new(
            (1 << 25) + u32::try_from(metadata.len()).map_err(|_| IrSubmitError::OutOfMemory)?,
        );
        image.texture = None;
        image.extent = extent;
        image.planes = alloc::vec![codegen::PlaneLayout {
            offset: 0,
            stride: sub.row_pitch,
            size: sub.size
        }];
        resource.id = id;
        resource.size = sub.size;
        metadata
            .try_reserve(1)
            .map_err(|_| IrSubmitError::OutOfMemory)?;
        bindings
            .try_reserve(1)
            .map_err(|_| IrSubmitError::OutOfMemory)?;
        metadata.push(resource);
        bindings.push(BoundObject {
            object: codegen::ObjectRef::External(id),
            allocation_offset: sub.offset,
            size: sub.size,
            ..base_binding
        });
        Ok(id)
    }

    pub(crate) fn ensure_image(
        &mut self,
        reference: ir::TextureRef<'_>,
        metadata: &mut Vec<codegen::ResourceMeta>,
        bindings: &mut Vec<BoundObject>,
    ) -> Result<codegen::ObjectId, IrSubmitError> {
        self.ensure_image_with_usage(reference, ir::TextureUsage::empty(), metadata, bindings)
    }

    fn ensure_image_with_usage(
        &mut self,
        reference: ir::TextureRef<'_>,
        additional_usage: ir::TextureUsage,
        metadata: &mut Vec<codegen::ResourceMeta>,
        bindings: &mut Vec<BoundObject>,
    ) -> Result<codegen::ObjectId, IrSubmitError> {
        let id = image_object_id(reference.slot())?;
        if metadata.iter().any(|resource| resource.id == id) {
            return Ok(id);
        }
        let descriptor = self.resources.texture(reference)?;
        let image = self.texture(reference)?;
        append_image_resource(
            id,
            image.as_ref(),
            descriptor,
            descriptor.usage() | additional_usage,
            metadata,
            bindings,
        )?;
        Ok(id)
    }

    pub(crate) fn ensure_buffer(
        &mut self,
        reference: ir::BufferRef<'_>,
        metadata: &mut Vec<codegen::ResourceMeta>,
        bindings: &mut Vec<BoundObject>,
    ) -> Result<codegen::ObjectId, IrSubmitError> {
        let id = buffer_object_id(reference.slot())?;
        if metadata.iter().any(|resource| resource.id == id) {
            return Ok(id);
        }
        let descriptor = self.resources.buffer(reference)?;
        let buffer = self.buffer(reference)?;
        metadata
            .try_reserve(1)
            .map_err(|_| IrSubmitError::OutOfMemory)?;
        metadata.push(codegen::ResourceMeta {
            id,
            size: descriptor.size(),
            kind: codegen::ResourceKind::Buffer {
                usage: descriptor.usage(),
            },
        });
        bindings
            .try_reserve(1)
            .map_err(|_| IrSubmitError::OutOfMemory)?;
        bindings.push(BoundObject {
            object: codegen::ObjectRef::External(id),
            attachment_token: buffer.attachment_token,
            allocation_offset: 0,
            size: descriptor.size(),
        });
        Ok(id)
    }

    pub(crate) fn ensure_pipeline(
        &self,
        reference: ir::RenderPipelineRef<'_>,
        metadata: &mut Vec<codegen::PipelineMeta>,
    ) -> Result<codegen::PipelineId, IrSubmitError> {
        let id = pipeline_object_id(reference.slot())?;
        if metadata.iter().any(|pipeline| pipeline.id == id) {
            return Ok(id);
        }
        let descriptor = self.resources.render_pipeline(reference)?;
        metadata
            .try_reserve(1)
            .map_err(|_| IrSubmitError::OutOfMemory)?;
        metadata.push(codegen::PipelineMeta { id, descriptor });
        Ok(id)
    }

    fn materialize_generated(
        &mut self,
        compiled: &codegen::RelocatablePm4,
        bindings: &mut Vec<BoundObject>,
    ) -> Result<Option<GeneratedProgress>, IrSubmitError> {
        if compiled.generated_objects.is_empty() {
            return Ok(None);
        }
        let mut placements = Vec::new();
        placements
            .try_reserve_exact(compiled.generated_objects.len())
            .map_err(|_| IrSubmitError::OutOfMemory)?;
        let mut total = 0u64;
        for generated in &compiled.generated_objects {
            if generated.bytes.is_empty()
                || generated.alignment == 0
                || !generated.alignment.is_power_of_two()
            {
                return Err(IrSubmitError::Unsupported(
                    UnsupportedIrFeature::ResourceState,
                ));
            }
            total = align_up(total, generated.alignment)?;
            let size =
                u64::try_from(generated.bytes.len()).map_err(|_| IrSubmitError::OutOfMemory)?;
            placements.push((generated.id, total, size));
            total = total.checked_add(size).ok_or(IrSubmitError::OutOfMemory)?;
        }
        let (scratch_token, scratch_size) = {
            let scratch = self.scratch(total)?;
            // The generated-object offsets already describe disjoint ranges
            // in the retained coherent scratch buffer.  Write each object
            // directly instead of assembling and then copying a second full
            // staging Vec on every submit. Alignment gaps are never addressed
            // by PM4 and therefore do not require initialization.
            for (generated, (_, offset, size)) in compiled
                .generated_objects
                .iter()
                .zip(placements.iter().copied())
            {
                if usize::try_from(size).ok() != Some(generated.bytes.len()) {
                    return Err(IrSubmitError::OutOfMemory);
                }
                scratch.write(offset, &generated.bytes)?;
            }
            (scratch.attachment_token, scratch.logical_size)
        };
        let progress = compiled
            .generated_objects
            .iter()
            .zip(placements.iter())
            .find_map(|(generated, (_, offset, _))| {
                (generated.kind == codegen::GeneratedObjectKind::CcuSequence)
                    .then_some((generated.id, *offset))
            })
            .map(|(id, offset)| {
                let expected = compiled
                    .fixups
                    .iter()
                    .filter(|fixup| fixup.object == codegen::ObjectRef::Generated(id))
                    .count();
                u32::try_from(expected)
                    .map(|expected| GeneratedProgress { offset, expected })
                    .map_err(|_| IrSubmitError::OutOfMemory)
            })
            .transpose()?;
        bindings
            .try_reserve_exact(placements.len())
            .map_err(|_| IrSubmitError::OutOfMemory)?;
        for (id, offset, size) in placements {
            let end = offset.checked_add(size).ok_or(IrSubmitError::OutOfMemory)?;
            if end > scratch_size {
                return Err(IrSubmitError::Unsupported(
                    UnsupportedIrFeature::ResourceState,
                ));
            }
            bindings.push(BoundObject {
                object: codegen::ObjectRef::Generated(id),
                attachment_token: scratch_token,
                allocation_offset: offset,
                size,
            });
        }
        Ok(progress)
    }
}

/// Reject unavailable commands before an upload, native submission, or cold mapping.
pub(crate) fn validate_fixed_command_subset(
    commands: &ir::CommandBuffer<'_, '_>,
) -> Result<(), IrSubmitError> {
    for command in commands.commands() {
        if !matches!(
            command,
            ir::Command::WriteBuffer { .. }
                | ir::Command::CopyBufferToBuffer { .. }
                | ir::Command::WriteTexture { .. }
                | ir::Command::CopyTextureToTexture { .. }
                | ir::Command::BlitTexture { .. }
                | ir::Command::ResourceBarrier(_)
                | ir::Command::BeginRenderPass(_)
                | ir::Command::EndRenderPass
                | ir::Command::SetPipeline(_)
                | ir::Command::SetVertexBuffer { .. }
                | ir::Command::SetIndexBuffer { .. }
                | ir::Command::SetTexture(_)
                | ir::Command::SetSampler(_)
                | ir::Command::SetUniforms(_)
                | ir::Command::SetScissor(_)
                | ir::Command::SetViewport(_)
                | ir::Command::Draw { .. }
                | ir::Command::DrawIndexed { .. }
        ) {
            #[cfg(feature = "programmable")]
            if matches!(
                command,
                ir::Command::SetProgrammablePipeline(_)
                    | ir::Command::SetBindGroup { .. }
                    | ir::Command::BeginComputePass
                    | ir::Command::EndComputePass
                    | ir::Command::SetComputePipeline(_)
                    | ir::Command::Dispatch { .. }
                    | ir::Command::SetVertexBufferSlot { .. }
                    | ir::Command::SetPushConstants { .. }
                    | ir::Command::SetDrawIndex(_)
                    | ir::Command::DrawInstanced { .. }
                    | ir::Command::DrawIndexedInstanced { .. }
            ) {
                continue;
            }
            return Err(IrSubmitError::Unsupported(
                UnsupportedIrFeature::ProgrammableExecution,
            ));
        }
    }
    Ok(())
}

struct PreparedBgraUpload<'data> {
    pixels: Cow<'data, [u8]>,
    bytes_per_row: u32,
}

fn prepare_bgra_upload<'data>(
    format: ir::TextureFormat,
    write: ir::TextureWrite<'data>,
) -> Result<PreparedBgraUpload<'data>, IrSubmitError> {
    if matches!(
        format,
        ir::TextureFormat::Bgra8Unorm | ir::TextureFormat::Bgra8UnormSrgb
    ) {
        return Ok(PreparedBgraUpload {
            pixels: Cow::Borrowed(write.data()),
            bytes_per_row: write.bytes_per_row(),
        });
    }
    if !matches!(
        format,
        ir::TextureFormat::Rgba8Unorm
            | ir::TextureFormat::Rgba8UnormSrgb
            | ir::TextureFormat::R8Unorm
            | ir::TextureFormat::Rg8Unorm
    ) {
        return Err(IrSubmitError::Unsupported(
            UnsupportedIrFeature::TextureUpload,
        ));
    }

    let area = write.destination();
    let destination_stride = area
        .width()
        .checked_mul(ir::TextureFormat::Bgra8Unorm.bytes_per_pixel().unwrap())
        .ok_or(IrSubmitError::InvalidIr(ir::Error::Overflow))?;
    let destination_len = usize::try_from(
        u64::from(destination_stride)
            .checked_mul(u64::from(area.height()))
            .ok_or(IrSubmitError::InvalidIr(ir::Error::Overflow))?,
    )
    .map_err(|_| IrSubmitError::OutOfMemory)?;
    let logical_row_bytes = area
        .width()
        .checked_mul(format.bytes_per_pixel().ok_or(IrSubmitError::Unsupported(
            UnsupportedIrFeature::ImageLayout,
        ))?)
        .ok_or(IrSubmitError::InvalidIr(ir::Error::Overflow))?;
    let mut pixels = Vec::new();
    pixels
        .try_reserve_exact(destination_len)
        .map_err(|_| IrSubmitError::OutOfMemory)?;
    pixels.resize(destination_len, 0);

    for row in 0..area.height() {
        let source_start = usize::try_from(
            u64::from(row)
                .checked_mul(u64::from(write.bytes_per_row()))
                .ok_or(IrSubmitError::InvalidIr(ir::Error::Overflow))?,
        )
        .map_err(|_| IrSubmitError::InvalidIr(ir::Error::Overflow))?;
        let source_end = source_start
            .checked_add(logical_row_bytes as usize)
            .ok_or(IrSubmitError::InvalidIr(ir::Error::Overflow))?;
        let source = write
            .data()
            .get(source_start..source_end)
            .ok_or(IrSubmitError::InvalidIr(ir::Error::OutOfBounds))?;
        let destination_start = usize::try_from(u64::from(row) * u64::from(destination_stride))
            .map_err(|_| IrSubmitError::InvalidIr(ir::Error::Overflow))?;
        let destination =
            &mut pixels[destination_start..destination_start + destination_stride as usize];
        match format {
            ir::TextureFormat::Rgba8Unorm | ir::TextureFormat::Rgba8UnormSrgb => {
                for (source, destination) in
                    source.chunks_exact(4).zip(destination.chunks_exact_mut(4))
                {
                    destination.copy_from_slice(&[source[2], source[1], source[0], source[3]]);
                }
            }
            ir::TextureFormat::R8Unorm => {
                for (&alpha, destination) in source.iter().zip(destination.chunks_exact_mut(4)) {
                    destination.copy_from_slice(&[0, 0, 0, alpha]);
                }
            }
            ir::TextureFormat::Rg8Unorm => {
                for (source, destination) in
                    source.chunks_exact(2).zip(destination.chunks_exact_mut(4))
                {
                    destination.copy_from_slice(&[0, source[1], source[0], 255]);
                }
            }
            _ => unreachable!(),
        }
    }

    Ok(PreparedBgraUpload {
        pixels: Cow::Owned(pixels),
        bytes_per_row: destination_stride,
    })
}

fn image_object_id(slot: usize) -> Result<codegen::ObjectId, IrSubmitError> {
    let slot = u32::try_from(slot).map_err(|_| IrSubmitError::OutOfMemory)?;
    Ok(codegen::ObjectId::new(
        IMAGE_OBJECT_BASE
            .checked_add(slot)
            .ok_or(IrSubmitError::OutOfMemory)?,
    ))
}

fn buffer_object_id(slot: usize) -> Result<codegen::ObjectId, IrSubmitError> {
    let slot = u32::try_from(slot).map_err(|_| IrSubmitError::OutOfMemory)?;
    Ok(codegen::ObjectId::new(
        BUFFER_OBJECT_BASE
            .checked_add(slot)
            .ok_or(IrSubmitError::OutOfMemory)?,
    ))
}

fn append_image_resource(
    id: codegen::ObjectId,
    image: &crate::resource::RawImage,
    descriptor: ir::TextureDesc,
    usage: ir::TextureUsage,
    metadata: &mut Vec<codegen::ResourceMeta>,
    bindings: &mut Vec<BoundObject>,
) -> Result<(), IrSubmitError> {
    if image.logical_format != descriptor.format()
        || metadata.iter().any(|resource| resource.id == id)
        || bindings
            .iter()
            .any(|binding| binding.object == codegen::ObjectRef::External(id))
    {
        return Err(IrSubmitError::Unsupported(
            UnsupportedIrFeature::ResourceState,
        ));
    }
    let plane_count = usize::try_from(image.layout.plane_count)
        .map_err(|_| IrSubmitError::Unsupported(UnsupportedIrFeature::ImageLayout))?;
    let mut planes = Vec::new();
    // Fixed render passes address layer zero. Retain the full allocation in
    // RawImage while granting this depth attachment only its first tiled layer.
    let bound_size = if descriptor.format() == ir::TextureFormat::Depth32Float {
        u64::from(image.layout.planes[0].array_pitch)
    } else {
        image.allocation_size()
    };
    planes
        .try_reserve_exact(plane_count)
        .map_err(|_| IrSubmitError::OutOfMemory)?;
    for plane in &image.layout.planes[..plane_count] {
        planes.push(codegen::PlaneLayout {
            offset: plane.offset,
            stride: plane.row_pitch,
            size: plane.size.min(bound_size),
        });
    }
    metadata
        .try_reserve(1)
        .map_err(|_| IrSubmitError::OutOfMemory)?;
    let modifier = if image.layout.modifier == gpu_raw::GPU_IMAGE_MODIFIER_LINEAR {
        codegen::ImageModifier::Linear
    } else if image.layout.modifier == adreno_a6xx_layout::IMAGE_MODIFIER_TILE6_3_DEPTH {
        codegen::ImageModifier::A6xxTile6_3Depth
    } else if image.layout.modifier == adreno_a6xx_layout::IMAGE_MODIFIER_TILE6_3_COLOR {
        codegen::ImageModifier::A6xxTile6_3Color
    } else {
        return Err(IrSubmitError::Unsupported(
            UnsupportedIrFeature::ImageLayout,
        ));
    };
    metadata.push(codegen::ResourceMeta {
        id,
        size: bound_size,
        kind: codegen::ResourceKind::Image(codegen::ImageMeta {
            conversion: image.conversion,
            texture: image.texture,
            format: descriptor.format(),
            storage_format: match descriptor.format() {
                ir::TextureFormat::Depth32Float
                | ir::TextureFormat::Rgba16Float
                | ir::TextureFormat::Rgba32Float => descriptor.format(),
                ir::TextureFormat::Bgra8Unorm
                | ir::TextureFormat::Rgba8Unorm
                | ir::TextureFormat::R8Unorm
                | ir::TextureFormat::Rg8Unorm
                | ir::TextureFormat::Bgra8UnormSrgb
                | ir::TextureFormat::Rgba8UnormSrgb => ir::TextureFormat::Bgra8Unorm,
                ir::TextureFormat::Nv12 => ir::TextureFormat::Nv12,
            },
            extent: descriptor.extent(),
            usage,
            modifier,
            planes,
        }),
    });
    bindings
        .try_reserve(1)
        .map_err(|_| IrSubmitError::OutOfMemory)?;
    bindings.push(BoundObject {
        object: codegen::ObjectRef::External(id),
        attachment_token: image.attachment_token,
        allocation_offset: 0,
        size: bound_size,
    });
    Ok(())
}

fn pipeline_object_id(slot: usize) -> Result<codegen::PipelineId, IrSubmitError> {
    let slot = u32::try_from(slot).map_err(|_| IrSubmitError::OutOfMemory)?;
    Ok(codegen::PipelineId::new(
        PIPELINE_OBJECT_BASE
            .checked_add(slot)
            .ok_or(IrSubmitError::OutOfMemory)?,
    ))
}

fn align_up(value: u64, alignment: u64) -> Result<u64, IrSubmitError> {
    value
        .checked_add(alignment - 1)
        .map(|value| value & !(alignment - 1))
        .ok_or(IrSubmitError::OutOfMemory)
}

fn require_texture_upload_format(format: ir::TextureFormat) -> Result<(), IrSubmitError> {
    #[cfg(feature = "programmable")]
    if matches!(
        format,
        ir::TextureFormat::Depth32Float
            | ir::TextureFormat::Rgba16Float
            | ir::TextureFormat::Rgba32Float
    ) {
        return Ok(());
    }
    match format {
        ir::TextureFormat::Bgra8Unorm
        | ir::TextureFormat::Rgba8Unorm
        | ir::TextureFormat::R8Unorm
        | ir::TextureFormat::Rg8Unorm
        | ir::TextureFormat::Bgra8UnormSrgb
        | ir::TextureFormat::Rgba8UnormSrgb => Ok(()),
        ir::TextureFormat::Rgba16Float
        | ir::TextureFormat::Rgba32Float
        | ir::TextureFormat::Nv12
        | ir::TextureFormat::Depth32Float => Err(IrSubmitError::Unsupported(
            UnsupportedIrFeature::TextureUpload,
        )),
    }
}

#[cfg(test)]
mod tests {
    use alloc::{borrow::Cow, vec};

    use super::{
        MAX_DRAWS_PER_SUBMIT, MAX_TEXTURED_DRAWS_PER_SUBMIT, prepare_bgra_upload,
        require_texture_upload_format, split_submission_operations,
    };
    use crate::ir;
    #[cfg(not(feature = "programmable"))]
    use crate::{IrSubmitError, UnsupportedIrFeature};

    #[test]
    fn oversized_render_pass_is_split_with_store_load_and_state_replay() {
        let target = super::codegen::ObjectId::new(7);
        let pipeline = super::codegen::PipelineId::new(9);
        let area = ir::PixelRect::new(0, 0, 64, 64).unwrap();
        let pass = super::codegen::RenderPass {
            target,
            area,
            load: ir::LoadOp::Clear(ir::Color::rgba(0.1, 0.2, 0.3, 1.0).unwrap()),
            store: ir::StoreOp::DontCare,
            depth: None,
        };
        let mut source = vec![
            super::codegen::Operation::BeginRenderPass(pass),
            super::codegen::Operation::SetPipeline(pipeline),
        ];
        for first_vertex in 0..=MAX_DRAWS_PER_SUBMIT {
            source.push(super::codegen::Operation::Draw {
                vertex_count: 3,
                first_vertex: first_vertex as u32,
            });
        }
        source.push(super::codegen::Operation::EndRenderPass);

        let chunks = split_submission_operations(&source, MAX_DRAWS_PER_SUBMIT).unwrap();
        assert_eq!(chunks.len(), 2);
        assert_eq!(
            chunks[0]
                .iter()
                .filter(|operation| matches!(operation, super::codegen::Operation::Draw { .. }))
                .count(),
            MAX_DRAWS_PER_SUBMIT
        );
        assert!(matches!(
            chunks[0].first(),
            Some(super::codegen::Operation::BeginRenderPass(
                super::codegen::RenderPass {
                    store: ir::StoreOp::Store,
                    ..
                }
            ))
        ));
        assert!(matches!(
            chunks[0].last(),
            Some(super::codegen::Operation::EndRenderPass)
        ));
        assert!(matches!(
            chunks[1].first(),
            Some(super::codegen::Operation::BeginRenderPass(
                super::codegen::RenderPass {
                    load: ir::LoadOp::Load,
                    store: ir::StoreOp::DontCare,
                    ..
                }
            ))
        ));
        assert_eq!(
            chunks[1].get(1),
            Some(&super::codegen::Operation::SetPipeline(pipeline))
        );
        assert_eq!(
            chunks[1]
                .iter()
                .filter(|operation| matches!(operation, super::codegen::Operation::Draw { .. }))
                .count(),
            1
        );
        assert!(matches!(
            chunks[1].last(),
            Some(super::codegen::Operation::EndRenderPass)
        ));
    }

    #[test]
    fn textured_render_pass_uses_the_smaller_wire_budget() {
        let target = super::codegen::ObjectId::new(7);
        let texture = super::codegen::ObjectId::new(8);
        let area = ir::PixelRect::new(0, 0, 64, 64).unwrap();
        let pass = super::codegen::RenderPass {
            target,
            area,
            load: ir::LoadOp::Load,
            store: ir::StoreOp::Store,
            depth: None,
        };
        let mut source = vec![
            super::codegen::Operation::BeginRenderPass(pass),
            super::codegen::Operation::SetTexture(texture),
        ];
        for first_vertex in 0..=MAX_TEXTURED_DRAWS_PER_SUBMIT {
            source.push(super::codegen::Operation::Draw {
                vertex_count: 3,
                first_vertex: first_vertex as u32,
            });
        }
        source.push(super::codegen::Operation::EndRenderPass);

        let chunks = split_submission_operations(&source, MAX_DRAWS_PER_SUBMIT).unwrap();
        assert_eq!(chunks.len(), 2);
        assert_eq!(
            chunks[0]
                .iter()
                .filter(|operation| matches!(operation, super::codegen::Operation::Draw { .. }))
                .count(),
            MAX_TEXTURED_DRAWS_PER_SUBMIT
        );
        assert!(chunks[1].iter().any(
            |operation| matches!(operation, super::codegen::Operation::SetTexture(bound) if *bound == texture)
        ));
        assert_eq!(
            chunks[1]
                .iter()
                .filter(|operation| matches!(operation, super::codegen::Operation::Draw { .. }))
                .count(),
            1
        );
    }

    #[test]
    fn small_clear_copy_and_cursor_pass_remain_one_submission() {
        let target = super::codegen::ObjectId::new(7);
        let source = super::codegen::ObjectId::new(8);
        let pipeline = super::codegen::PipelineId::new(9);
        let area = ir::PixelRect::new(0, 0, 64, 64).unwrap();
        let operations = vec![
            super::codegen::Operation::BeginRenderPass(super::codegen::RenderPass {
                target,
                area,
                load: ir::LoadOp::Clear(ir::Color::rgba(0.1, 0.2, 0.3, 1.0).unwrap()),
                store: ir::StoreOp::Store,
                depth: None,
            }),
            super::codegen::Operation::EndRenderPass,
            super::codegen::Operation::CopyTextureToTexture {
                source,
                source_rect: area,
                destination: target,
                destination_rect: area,
            },
            super::codegen::Operation::BeginRenderPass(super::codegen::RenderPass {
                target,
                area,
                load: ir::LoadOp::Load,
                store: ir::StoreOp::Store,
                depth: None,
            }),
            super::codegen::Operation::SetPipeline(pipeline),
            super::codegen::Operation::Draw {
                vertex_count: 6,
                first_vertex: 0,
            },
            super::codegen::Operation::EndRenderPass,
        ];

        let chunks = split_submission_operations(&operations, MAX_DRAWS_PER_SUBMIT).unwrap();
        assert_eq!(chunks, vec![operations]);
    }

    #[test]
    fn logical_color_and_mask_uploads_are_supported() {
        for format in [
            ir::TextureFormat::Bgra8Unorm,
            ir::TextureFormat::Rgba8Unorm,
            ir::TextureFormat::R8Unorm,
            ir::TextureFormat::Rg8Unorm,
            ir::TextureFormat::Bgra8UnormSrgb,
            ir::TextureFormat::Rgba8UnormSrgb,
        ] {
            assert!(require_texture_upload_format(format).is_ok());
        }
        #[cfg(not(feature = "programmable"))]
        assert!(matches!(
            require_texture_upload_format(ir::TextureFormat::Depth32Float),
            Err(IrSubmitError::Unsupported(
                UnsupportedIrFeature::TextureUpload
            ))
        ));
        #[cfg(feature = "programmable")]
        for format in [
            ir::TextureFormat::Depth32Float,
            ir::TextureFormat::Rgba16Float,
            ir::TextureFormat::Rgba32Float,
        ] {
            assert!(require_texture_upload_format(format).is_ok());
        }
    }

    #[test]
    fn native_bgra_upload_keeps_large_payload_borrowed() {
        let area = ir::PixelRect::new(0, 0, 640, 640).unwrap();
        let pixels = vec![0x5a; 640 * 640 * 4];
        let write = ir::TextureWrite::new(area, 640 * 4, &pixels).unwrap();
        let upload = prepare_bgra_upload(ir::TextureFormat::Bgra8Unorm, write).unwrap();

        assert!(matches!(upload.pixels, Cow::Borrowed(_)));
        assert_eq!(upload.bytes_per_row, 640 * 4);
        assert_eq!(upload.pixels.as_ref(), pixels.as_slice());
    }

    #[test]
    fn rgba_upload_is_swizzled_to_tight_bgra_rows() {
        let area = ir::PixelRect::new(3, 5, 2, 2).unwrap();
        let pixels = [
            1, 2, 3, 4, 5, 6, 7, 8, 0xaa, 0xbb, 0xcc, 0xdd, 9, 10, 11, 12, 13, 14, 15, 16,
        ];
        let write = ir::TextureWrite::new(area, 12, &pixels).unwrap();
        let upload = prepare_bgra_upload(ir::TextureFormat::Rgba8Unorm, write).unwrap();

        assert!(matches!(upload.pixels, Cow::Owned(_)));
        assert_eq!(upload.bytes_per_row, 8);
        assert_eq!(
            upload.pixels.as_ref(),
            &[3, 2, 1, 4, 7, 6, 5, 8, 11, 10, 9, 12, 15, 14, 13, 16]
        );
    }

    #[test]
    fn rg_and_srgb_uploads_preserve_logical_components() {
        let area = ir::PixelRect::new(0, 0, 2, 1).unwrap();
        let rg = [17, 19, 231, 213];
        let upload = prepare_bgra_upload(
            ir::TextureFormat::Rg8Unorm,
            ir::TextureWrite::new(area, 4, &rg).unwrap(),
        )
        .unwrap();
        assert_eq!(upload.pixels.as_ref(), &[0, 19, 17, 255, 0, 213, 231, 255]);
        let rgba = [17, 19, 23, 255, 231, 213, 123, 128];
        let write = ir::TextureWrite::new(area, 8, &rgba).unwrap();
        let upload = prepare_bgra_upload(ir::TextureFormat::Rgba8UnormSrgb, write).unwrap();
        assert_eq!(
            upload.pixels.as_ref(),
            &[23, 19, 17, 255, 123, 213, 231, 128]
        );
        let write = ir::TextureWrite::new(area, 8, &rgba).unwrap();
        let upload = prepare_bgra_upload(ir::TextureFormat::Bgra8UnormSrgb, write).unwrap();
        assert!(matches!(upload.pixels, Cow::Borrowed(_)));
        assert_eq!(upload.pixels.as_ref(), &rgba);
    }

    #[test]
    fn alpha_mask_upload_expands_into_bgra_alpha() {
        let area = ir::PixelRect::new(0, 0, 3, 1).unwrap();
        let pixels = [0x11, 0x22, 0x33];
        let write = ir::TextureWrite::new(area, 3, &pixels).unwrap();
        let upload = prepare_bgra_upload(ir::TextureFormat::R8Unorm, write).unwrap();

        assert_eq!(upload.bytes_per_row, 12);
        assert_eq!(
            upload.pixels.as_ref(),
            &[0, 0, 0, 0x11, 0, 0, 0, 0x22, 0, 0, 0, 0x33]
        );
    }
}
