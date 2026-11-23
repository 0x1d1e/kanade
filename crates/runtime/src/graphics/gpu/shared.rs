use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process;
use std::rc::Rc;
use std::sync::Arc;

use vello::wgpu::{
    Adapter, Backends, BlendState, Device, DeviceDescriptor, DeviceLostReason, Instance,
    InstanceDescriptor, MemoryHints, Queue, RequestAdapterOptions, ShaderModule, Surface,
    TextureFormat,
};

use super::cut;
use super::pass::Pass;
use super::quads::QuadsShared;
use super::shader::Shader;
use super::wait::wait;

/*
 * one gpu device for every window: separate devices are separate contexts the driver switches
 * between, and each compiles every shader again on its first frame. Closing a normal window
 * drops both initialized renderers and the buffer pools its larger target needed; the next frame
 * that needs one lazily starts it again
 */
#[derive(Clone)]
pub struct Shared {
    pub adapter: Adapter,
    pub device: Device,
    pub queue: Queue,
    pub vello: Rc<RefCell<Option<vello::Renderer>>>,

    // how many times vello dropped its image atlas, which every window's images were in
    pub atlas_drops: Rc<Cell<u64>>,

    passes: ShaderModule,
    pub composite: Rc<Pass>,
    pub erase: Rc<Pass>,
    present: Rc<RefCell<HashMap<TextureFormat, Rc<Pass>>>>,
    pub quads: Rc<QuadsShared>,
    pub shaders: Rc<RefCell<HashMap<PathBuf, Rc<Shader>>>>,
}

impl Shared {
    pub fn present(&self, format: TextureFormat) -> Rc<Pass> {
        let mut present = self.present.borrow_mut();

        Rc::clone(present.entry(format).or_insert_with(|| {
            Rc::new(Pass::new(
                &self.device,
                &self.passes,
                "composite",
                format,
                None,
            ))
        }))
    }
}

// every window draws on the main thread, so thread locals are enough
thread_local! {
    // vulkan only: probing opengl too loaded EGL, mesa's llvm and the nvidia gl libraries, about 17 MiB
    static INSTANCE: Instance = Instance::new(InstanceDescriptor {
        backends: Backends::VULKAN,
        ..InstanceDescriptor::new_without_display_handle_from_env()
    });

    static SHARED: RefCell<Option<Shared>> = const { RefCell::new(None) };
}

// the surfaces of every window come from the same instance
pub fn instance() -> Instance {
    INSTANCE.with(Instance::clone)
}

// opened by the first window, with a gpu that can draw to its surface; later windows reuse it
pub fn get(surface: &Surface) -> Shared {
    SHARED.with_borrow_mut(|shared| shared.get_or_insert_with(|| open(surface)).clone())
}

// the device every window draws on, none before the first one has opened
pub(super) fn current() -> Option<Shared> {
    SHARED.with_borrow(Clone::clone)
}

// vello's pool lives in the renderer; dropping it on this device releases those buffers
pub(crate) fn release_pool() {
    let Some(shared) = current() else {
        return;
    };

    let dropped = shared.vello.borrow_mut().take().is_some();

    super::flush::release_pool();

    // dropping the renderers queues buffer destruction; process it even if no frame follows
    let _ = shared.device.poll(vello::wgpu::PollType::Poll);

    if dropped {
        shared.atlas_drops.set(shared.atlas_drops.get() + 1);
    }
}

fn open(surface: &Surface) -> Shared {
    let adapter_options = RequestAdapterOptions {
        compatible_surface: Some(surface),
        ..RequestAdapterOptions::default()
    };

    let adapter = wait(instance().request_adapter(&adapter_options))
        .expect("failed to find a gpu that can draw to the window");

    // a software driver draws on the cpu and keeps every texture in ram, so say which one was picked
    let info = adapter.get_info();

    eprintln!(
        "kanade: drawing with {} ({:?}, {:?})",
        info.name, info.backend, info.device_type
    );

    // cap Vulkan suballocation blocks (4–16 MiB device, 8 MiB host) instead of 256 MiB defaults
    let (device, queue) = wait(adapter.request_device(&DeviceDescriptor {
        memory_hints: MemoryHints::Manual {
            suballocated_device_memory_block_size: 4 * 1024 * 1024..16 * 1024 * 1024,
        },
        ..DeviceDescriptor::default()
    }))
    .expect("failed to open gpu");

    // one bad command only loses its frame, the default handler would panic and end the shell
    device.on_uncaptured_error(Arc::new(|error| eprintln!("kanade: gpu error: {error}")));

    /*
     * a driver reset or a gpu taken away loses every texture and pipeline; the runtime
     * cannot build them again yet, so it exits with a message instead of freezing
     */
    device.set_device_lost_callback(|reason, message| {
        // the device is also reported lost when it is dropped on the way out
        if reason == DeviceLostReason::Destroyed {
            return;
        }

        eprintln!("kanade: lost the gpu ({message}), start the shell again");

        process::exit(1);
    });

    let passes = Pass::module(&device);

    // the canvas holds premultiplied colors
    let over = Some(BlendState::PREMULTIPLIED_ALPHA_BLENDING);
    let composite = Rc::new(Pass::new(
        &device,
        &passes,
        "composite",
        TextureFormat::Rgba8Unorm,
        over,
    ));
    let erase = Rc::new(cut::erase(&device, &passes));
    let quads = Rc::new(QuadsShared::new(&device, &queue));

    Shared {
        adapter,
        device,
        queue,
        vello: Rc::new(RefCell::new(None)),
        atlas_drops: Rc::new(Cell::new(0)),
        passes,
        composite,
        erase,
        present: Rc::new(RefCell::new(HashMap::new())),
        quads,
        shaders: Rc::new(RefCell::new(HashMap::new())),
    }
}
