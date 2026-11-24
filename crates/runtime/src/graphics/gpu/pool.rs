use vello::wgpu::{
    Color, LoadOp, Operations, RenderPassColorAttachment, RenderPassDescriptor, StoreOp, Texture,
    TextureUsages,
};

use super::{Gpu, texture};

// keep enough spares for a canvas/group pass and a vello scratch without retaining transient spikes
const MAX_SPARE_CANVAS: usize = 2;
const MAX_SPARE_SCRATCH: usize = 1;

/*
 * textures the size of the window are needed several times a frame,
 * so finished ones are kept and handed out again instead of allocated
 */
impl Gpu {
    // a reused canvas still holds the last drawing, so it's cleared first
    pub(super) fn take_canvas(&mut self, width: u32, height: u32) -> Texture {
        let Some(canvas) = self.take(width, height, texture::CANVAS) else {
            return texture::canvas(&self.device, width, height);
        };

        self.clear(&canvas);

        canvas
    }

    // vello overwrites every pixel of it, so no clearing needed
    pub(super) fn take_scratch(&mut self, width: u32, height: u32) -> Texture {
        match self.take(width, height, texture::SCRATCH) {
            Some(scratch) => scratch,
            None => texture::scratch(&self.device, width, height),
        }
    }

    pub(super) fn give_back(&mut self, texture: Texture) {
        let usage = texture.usage();
        let limit = if usage == texture::CANVAS {
            MAX_SPARE_CANVAS
        } else if usage == texture::SCRATCH {
            MAX_SPARE_SCRATCH
        } else {
            return;
        };

        let retained = self.spare.iter().filter(|t| t.usage() == usage).count();
        if retained < limit {
            self.spare.push(texture);
        }
    }

    // a size the window left is not drawn again; a spare of the size it has now still is
    pub(super) fn evict_other_sizes(&mut self, width: u32, height: u32) {
        self.spare
            .retain(|texture| texture.width() == width && texture.height() == height);
    }

    // drop retained spares on visit collapse so device.poll can reclaim GPU device memory
    pub(crate) fn release_spares(&mut self) {
        self.spare.clear();
        self.spare.shrink_to_fit();
    }

    fn take(&mut self, width: u32, height: u32, usage: TextureUsages) -> Option<Texture> {
        let fits = |texture: &Texture| {
            texture.width() == width && texture.height() == height && texture.usage() == usage
        };

        let index = self.spare.iter().position(fits)?;

        Some(self.spare.swap_remove(index))
    }

    fn clear(&mut self, canvas: &Texture) {
        let view = texture::view(canvas);

        let attachment = RenderPassColorAttachment {
            view: &view,
            depth_slice: None,
            resolve_target: None,
            ops: Operations {
                load: LoadOp::Clear(Color::TRANSPARENT),
                store: StoreOp::Store,
            },
        };

        let encoder = self.frame.acquire(&self.device);

        encoder.begin_render_pass(&RenderPassDescriptor {
            color_attachments: &[Some(attachment)],
            ..Default::default()
        });
    }
}
