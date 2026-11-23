use std::cell::RefCell;
use std::rc::Rc;

use smithay_client_toolkit::shm::{Shm, raw::RawPool};
use wayland_client::{
    Connection, Dispatch, QueueHandle,
    protocol::{
        wl_buffer::{self, WlBuffer},
        wl_shm,
    },
};
use wayland_protocols::wp::single_pixel_buffer::v1::client::wp_single_pixel_buffer_manager_v1::{
    self, WpSinglePixelBufferManagerV1,
};

use super::WaylandState;

// User data for per-window 1x1 transparent wl_buffers used when hidden or empty without a GPU.
pub struct TransparentBuffer;

#[derive(Clone)]
pub struct HiddenBuffers {
    inner: Rc<RefCell<Inner>>,
}

struct Inner {
    spb: Option<WpSinglePixelBufferManagerV1>,
    shm: Shm,
    // One 4-byte shared-memory pool reused across windows when single-pixel-buffer is absent.
    pool: Option<RawPool>,
}

impl HiddenBuffers {
    pub fn new(spb: Option<WpSinglePixelBufferManagerV1>, shm: Shm) -> Self {
        Self {
            inner: Rc::new(RefCell::new(Inner {
                spb,
                shm,
                pool: None,
            })),
        }
    }

    pub fn create_buffer(&self, qh: &QueueHandle<WaylandState>) -> Option<WlBuffer> {
        let mut inner = self.inner.borrow_mut();

        if let Some(spb) = &inner.spb {
            return Some(spb.create_u32_rgba_buffer(0, 0, 0, 0, qh, TransparentBuffer));
        }

        if inner.pool.is_none() {
            let mut pool = RawPool::new(4, &inner.shm).ok()?;
            pool.mmap()[..4].fill(0);
            inner.pool = Some(pool);
        }

        let pool = inner.pool.as_mut()?;
        Some(pool.create_buffer(0, 1, 1, 4, wl_shm::Format::Argb8888, TransparentBuffer, qh))
    }
}

impl Dispatch<WpSinglePixelBufferManagerV1, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &WpSinglePixelBufferManagerV1,
        _: wp_single_pixel_buffer_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlBuffer, TransparentBuffer> for WaylandState {
    fn event(
        _: &mut Self,
        _: &WlBuffer,
        _: wl_buffer::Event,
        _: &TransparentBuffer,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
