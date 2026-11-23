mod atlas;
mod clip;
mod convert;
mod cut;
mod dispatch;
mod drain;
mod flush;
mod forget;
mod glyph;
mod gradient;
mod group;
mod image;
mod paint;
mod painted;
mod pass;
mod picture;
mod pool;
mod present;
mod quads;
mod shade;
mod shader;
mod shadow;
mod shape;
mod shared;
mod target;
mod texture;
mod wait;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use vello::peniko::ImageData;
use vello::wgpu::{
    BlendState, CommandEncoder, Device, Queue, Surface, SurfaceConfiguration, Texture,
    TextureFormat,
};

use crate::graphics::image::Bitmap;

use pass::Pass;
use shader::Shader;
use shared::Shared;

pub(crate) use drain::{after_frame, drain, note_submitted};
pub(crate) use shared::release_pool;

/*
 * the only part of the runtime that knows how drawing is done,
 * vello draws the shapes and wgpu runs everything else on the gpu
 */
pub struct Gpu {
    device: Device,
    queue: Queue,

    surface: Surface<'static>,
    config: SurfaceConfiguration,

    // one renderer for every window, see shared.rs
    vello: Rc<RefCell<Option<vello::Renderer>>>,

    // images already turned into vello's form, keyed by where the loaded image lives
    images: HashMap<usize, ImageData>,

    // images this window keeps copies of, and the ones it drew this frame
    shown: HashMap<usize, Arc<Bitmap>>,
    drawn: HashSet<usize>,

    // letters already drawn into pictures, none for letters without pixels like a space
    glyphs: HashMap<glyph::GlyphKey, Option<glyph::Glyph>>,

    // the visit whose glyph pictures were dropped; Rest's letters are in the atlas, not here
    glyph_generation: u64,

    quads: quads::Quads,

    // the shared count of atlas drops, and the one this window last sent its images again after
    atlas_drops: Rc<Cell<u64>>,
    atlas_seen: u64,

    // custom shaders, compiled once and kept by the path they were read from
    shaders: HashMap<PathBuf, Shader>,

    // finished window-sized textures waiting to be reused
    spare: Vec<Texture>,

    // last frame's vello results in the order they were painted, and how far this frame got
    painted: Vec<Option<painted::Painted>>,
    painting: usize,

    composite: Pass,
    present: Pass,
    erase: Pass,

    frame: FrameEncoder,
}

/*
 * per-frame command encoder shared across passes and submitted once in present (or flushed right
 * before vello's internal submission or an atlas restart that would overwrite unsubmitted reads)
 */
#[derive(Default)]
pub(super) struct FrameEncoder {
    encoder: Option<CommandEncoder>,
    atlas_used: bool,
}

impl FrameEncoder {
    pub(super) fn acquire(&mut self, device: &Device) -> &mut CommandEncoder {
        self.encoder
            .get_or_insert_with(|| device.create_command_encoder(&Default::default()))
    }

    pub(super) fn mark_atlas_used(&mut self) {
        self.atlas_used = true;
    }

    pub(super) fn flush_if_atlas_used(&mut self, device: &Device, queue: &Queue) {
        if self.atlas_used {
            self.flush(device, queue);
        }
    }

    pub(super) fn flush(&mut self, device: &Device, queue: &Queue) {
        self.atlas_used = false;
        if let Some(encoder) = self.encoder.take() {
            let submission = queue.submit([encoder.finish()]);
            drain::intermediate_submission(device, Some(submission));
        }
    }

    pub(super) fn take_or_create(&mut self, device: &Device) -> CommandEncoder {
        self.atlas_used = false;
        self.encoder
            .take()
            .unwrap_or_else(|| device.create_command_encoder(&Default::default()))
    }
}

impl Gpu {
    // the pointers are libwayland's display and surface, which have to outlive the gpu
    pub fn new(display: *mut c_void, surface: *mut c_void) -> Self {
        let surface = target::create(&shared::instance(), display, surface);

        let Shared {
            adapter,
            device,
            queue,
            vello,
            atlas_drops,
        } = shared::get(&surface);

        let config = target::configure(&surface, &adapter);

        // the canvas and the surface hold premultiplied colors
        let over = Some(BlendState::PREMULTIPLIED_ALPHA_BLENDING);

        let composite = Pass::new(&device, "composite", TextureFormat::Rgba8Unorm, over);
        let present = Pass::new(&device, "composite", config.format, None);
        let erase = cut::erase(&device);

        let quads = quads::Quads::new(&device, &queue);

        Self {
            device,
            queue,

            surface,
            config,

            vello,

            images: HashMap::new(),
            shown: HashMap::new(),
            drawn: HashSet::new(),
            glyphs: HashMap::new(),
            glyph_generation: 0,
            quads,
            atlas_drops,
            atlas_seen: 0,

            shaders: HashMap::new(),
            spare: Vec::new(),

            painted: Vec::new(),
            painting: 0,

            composite,
            present,
            erase,

            frame: FrameEncoder::default(),
        }
    }
}
