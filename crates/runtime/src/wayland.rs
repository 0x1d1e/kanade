mod capture;
mod compositor;
pub(crate) mod data_control;
mod data_device;
mod effect;
mod hidden;
mod idle;
mod ime;
mod keyboard;
mod layer;
mod normal;
mod output;
mod pointer;
mod ready;
mod redraw;
mod scale;
mod seat;
mod socket;
mod surface;
mod toplevels;
mod transfer;
mod ui;
mod update;
mod wake;
mod windows;

use std::collections::HashMap;
use std::time::Duration;

use smithay_client_toolkit::reexports::protocols::ext::background_effect::v1::client::ext_background_effect_manager_v1::ExtBackgroundEffectManagerV1;
use smithay_client_toolkit::reexports::protocols::ext::idle_notify::v1::client::{
    ext_idle_notification_v1::ExtIdleNotificationV1, ext_idle_notifier_v1::ExtIdleNotifierV1,
};
use smithay_client_toolkit::reexports::protocols::wp::{
    fractional_scale::v1::client::wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
    viewporter::client::wp_viewporter::WpViewporter,
};
use smithay_client_toolkit::{
    compositor::CompositorState,
    data_device_manager::{DataDeviceManagerState, data_device::DataDevice},
    delegate_dispatch2, delegate_registry,
    output::OutputState,
    reexports::{
        calloop::{EventLoop, LoopHandle},
        calloop_wayland_source::WaylandSource,
    },
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{SeatState, pointer::ThemedPointer},
    shell::{wlr_layer::LayerShell, xdg::XdgShell},
    shm::{Shm, ShmHandler},
};
use wayland_client::{
    Connection, QueueHandle,
    backend::ObjectId,
    globals::registry_queue_init,
    protocol::{wl_keyboard::WlKeyboard, wl_surface::WlSurface},
};
use wayland_protocols::wp::single_pixel_buffer::v1::client::wp_single_pixel_buffer_manager_v1::WpSinglePixelBufferManagerV1;
use wayland_protocols_wlr::foreign_toplevel::v1::client::zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1;

use crate::ipc::IpcHandlers;
use crate::ui_scale;
use crate::window::Named;
use crate::{Cursor, LayerWindow, Modifiers, Monitor};
use capture::Captures;
pub use effect::blur_available;
use hidden::HiddenBuffers;
use ime::Ime;
use toplevels::Toplevel;

use surface::{OpenWindow, View};

struct WaylandState {
    // every window has its own surface and optional gpu, and is dropped before the connection
    windows: Vec<OpenWindow>,

    // each of these gets a window on every monitor, including ones plugged in later
    per_monitor: Vec<fn(&Monitor) -> LayerWindow>,

    // keys do not say which window they are for, so the window that has focus is kept
    keyboard_focus: Option<WlSurface>,

    // the modifier keys held, which a key event does not say
    modifiers: Modifiers,

    registry: RegistryState,
    output: OutputState,
    seat: SeatState,

    // kept so new windows can be made while the shell runs
    compositor: CompositorState,
    layer_shell: LayerShell,
    xdg_shell: XdgShell,
    shm: Shm,

    // text from the clipboard, none when the compositor has no data device manager
    data_device_manager: Option<DataDeviceManagerState>,
    data_device: Option<DataDevice>,

    // clipboard management via ext-data-control or zwlr-data-control
    data_control_enabled: bool,
    data_control_manager: Option<data_control::DataControlManager>,
    data_control_device: Option<data_control::DataControlDevice>,
    data_control_active_offer: Option<data_control::ActiveOffer>,
    data_control_offers: HashMap<ObjectId, Vec<String>>,

    // both are needed for fractional scales like 1.25, none when the compositor lacks one
    fractional_scale: Option<WpFractionalScaleManagerV1>,
    viewporter: Option<WpViewporter>,

    // shared 1x1 transparent buffer factory for hidden or empty windows without a gpu
    hidden_buffers: HiddenBuffers,

    // the compositor's input method for the focused text input, none without its text-input-v3
    ime: Option<Ime>,

    // blur behind the panes of a layer window, none when the compositor has no `ext-background-effect`
    background_effect: Option<ExtBackgroundEffectManagerV1>,

    // one-shot output frames over the compositor's screencopy, none without its manager
    captures: Option<Captures>,

    // the windows the compositor lists, none without its toplevel management
    toplevel_manager: Option<ZwlrForeignToplevelManagerV1>,
    toplevels: HashMap<ObjectId, Toplevel>,

    // idle followed per timeout `idle::watch` asks for, none without the compositor's idle notifier
    idle_notifier: Option<ExtIdleNotifierV1>,
    idle_notifications: Vec<(Duration, ExtIdleNotificationV1)>,

    // the gpu draws through libwayland's own display, and cursors are set through it
    connection: Connection,

    // kept so they can be released when the mouse or keyboard is unplugged
    pointer_device: Option<ThemedPointer<()>>,
    keyboard_device: Option<WlKeyboard>,

    // what the pointer was last set to on one of the windows, none after it leaves
    cursor_shown: Option<Cursor>,

    qh: QueueHandle<WaylandState>,

    // the keyboard repeats a held key on a timer in the event loop
    loop_handle: LoopHandle<'static, WaylandState>,

    running: bool,
}

// the state is dropped before the event loop, which holds the connection the gpu draws through
pub struct WaylandApp {
    state: WaylandState,

    event_loop: EventLoop<'static, WaylandState>,
}

impl WaylandApp {
    pub fn new(
        views: Vec<fn() -> LayerWindow>,
        normal_views: Vec<Named>,
        per_monitor: Vec<fn(&Monitor) -> LayerWindow>,
        handlers: IpcHandlers,
        data_control: bool,
    ) -> Self {
        // the scale asked before the runtime started is the one windows open at
        ui_scale::adopt();

        let connection = connect();

        let event_loop = EventLoop::try_new().expect("failed to create event loop");

        let (globals, event_queue) =
            registry_queue_init(&connection).expect("failed to discover Wayland globals");

        let qh = event_queue.handle();

        let compositor =
            CompositorState::bind(&globals, &qh).expect("failed to bind wl_compositor");

        let layer_shell = LayerShell::bind(&globals, &qh).expect("failed to bind wlr-layer-shell");

        let xdg_shell = XdgShell::bind(&globals, &qh).expect("failed to bind xdg-shell");

        let shm = Shm::bind(&globals, &qh).expect("failed to bind wl_shm");

        let toplevel_manager = toplevels::bind(&globals, &qh);

        let idle_notifier = idle::bind(&globals, &qh);

        let data_device_manager = DataDeviceManagerState::bind(&globals, &qh).ok();
        let data_control_manager = if data_control {
            data_control::bind(&globals, &qh)
        } else {
            None
        };

        let fractional_scale = globals.bind(&qh, 1..=1, ()).ok();
        let viewporter = globals.bind(&qh, 1..=1, ()).ok();
        let single_pixel_buffer: Option<WpSinglePixelBufferManagerV1> =
            globals.bind(&qh, 1..=1, ()).ok();
        let hidden_buffers =
            HiddenBuffers::new(single_pixel_buffer, Shm::from(shm.wl_shm().clone()));
        let background_effect = globals.bind(&qh, 1..=1, ()).ok();
        let captures = capture::bind(&globals, &qh);
        let capable = captures.is_some();
        let ime = ime::bind(&globals, &qh);

        // windows per monitor are opened once the compositor describes each monitor
        let mut state = WaylandState {
            windows: Vec::new(),

            per_monitor,

            keyboard_focus: None,
            modifiers: Modifiers::default(),

            registry: RegistryState::new(&globals),
            output: OutputState::new(&globals, &qh),
            seat: SeatState::new(&globals, &qh),

            compositor,
            layer_shell,
            xdg_shell,
            shm,

            data_device_manager,
            data_device: None,

            data_control_enabled: data_control,
            data_control_manager,
            data_control_device: None,
            data_control_active_offer: None,
            data_control_offers: HashMap::new(),

            fractional_scale,
            viewporter,

            hidden_buffers,

            background_effect,

            captures,

            ime,

            toplevel_manager,
            toplevels: HashMap::new(),

            idle_notifier,
            idle_notifications: Vec::new(),

            connection: connection.clone(),

            pointer_device: None,
            cursor_shown: None,
            keyboard_device: None,

            qh,

            loop_handle: event_loop.handle(),

            running: true,
        };

        for view in views {
            state.open(View::Plain(view), None);
        }

        for (name, view) in normal_views {
            state.open_normal(name, view);
        }

        WaylandSource::new(connection, event_queue)
            .insert(event_loop.handle())
            .expect("failed to insert Wayland source");

        socket::insert(&event_loop.handle(), handlers);

        wake::insert(&event_loop.handle());

        capture::insert(&event_loop.handle(), capable);

        // what was asked before the loop could be woken
        state.follow_idle();

        Self { state, event_loop }
    }

    pub fn run(&mut self) {
        while self.state.running {
            let result = self.event_loop.dispatch(None, &mut self.state);
            if let Some(error) = self.state.connection.protocol_error() {
                panic!("Wayland connection terminated with protocol error: {error}");
            }
            result.expect("failed to dispatch events");
        }
    }
}

impl ProvidesRegistryState for WaylandState {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }

    registry_handlers![OutputState, SeatState];
}

// the cursor theme fallback draws its icons into shared memory
impl ShmHandler for WaylandState {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

fn connect() -> Connection {
    Connection::connect_to_env().expect("failed to connect to Wayland")
}

delegate_registry!(WaylandState);

delegate_dispatch2!(WaylandState);
