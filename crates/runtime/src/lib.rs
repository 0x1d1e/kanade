#![deny(unsafe_code)]

//! Kanade's runtime: the Wayland event loop, windows, input, layout, drawing
//! and the Service store every view reads (ADR 0028). Third-party licenses
//! are listed in THIRD_PARTY_NOTICES.md.
//!
//! The only `unsafe` is glibc's allocator tuning (`allocator.rs`), read-only
//! font file mapping (`graphics/font.rs`), and handing the GPU libwayland's
//! surface (`graphics/gpu/target.rs`).

mod allocator;
mod animation;
mod app;
mod changes;
mod frame;
mod full;
mod graphics;
mod input;
mod ipc;
mod layer_window;
mod macros;
mod memory;
mod monitor;
mod placement;
mod style;
mod timing;
mod toplevels;
mod ui_scale;
mod unpoisoned;
mod wayland;
mod widgets;
mod window;

pub mod capture;
pub mod clock;
pub mod idle;
pub mod queue;
pub mod service;
pub mod ui;
pub mod worker;

pub use allocator::limit as limit_allocator;
pub use animation::request_frame;
pub use app::App;
pub use full::Full;
pub use graphics::continuous;
pub use graphics::font::{
    install as install_face, installed as installed_face, read_file as font_file_bytes,
};
pub use graphics::image::{
    Bitmap, Format as ImageFormat, ImageState, MOST_PIXELS, decode as decode_image, draw_svg,
    format as image_format,
};
pub use graphics::{Cap, Color, Gradient, Weight};
pub use input::cursor_names::{
    Crosshair, Default, Grab, Grabbing, Move, NotAllowed, Pointer, ResizeBottom, ResizeBottomLeft,
    ResizeBottomRight, ResizeHorizontal, ResizeLeft, ResizeRight, ResizeTop, ResizeTopLeft,
    ResizeTopRight, ResizeVertical, Text, Wait,
};
pub use input::paste;
pub use input::{Button, Cursor, Key, KeyboardState, Modifiers, Point, Scroll};
pub use ipc::{Draws, IpcCall, IpcReply, ipc_socket};
pub use layer_window::{
    Horizontal, InputArea, Keyboard, Layer, LayerWindow, Margin, Vertical, WindowSize, Zone,
};
pub use memory::release_visit;
pub use monitor::{Monitor, Monitors};
pub use placement::{Align, Center, End, Justify, Padding, Size, Start};
pub use style::{Fill, Image, Mask, Radius, Shadow};
pub use unpoisoned::{MutexExt, RwLockExt};
pub use wayland::data_control::on_selection as on_clipboard;
pub use widgets::{
    Arc, Canvas, Circle, Column, Line, Path, Rectangle, Reveal, Rise, Row, ScrollArea, Shape,
    Stack, Text, TextInput, Widget, single_line,
};

pub use placement::Justify::{SpaceAround, SpaceBetween, SpaceEvenly};
pub use placement::Size::Parent;
pub use toplevels::{FullscreenWindow, Toplevels};
pub use ui_scale::{set_ui_scale, ui_scale};
pub use wayland::blur_available;
pub use window::{Window, close_window, open_window, set_window_size, window_open, window_size};
