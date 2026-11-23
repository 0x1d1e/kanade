//! What each output's lock screen shows, as `kanade-lock` draws it: fonts, face and wallpaper.

use std::cell::OnceCell;
use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use fontconfig::{CharSet, FC_FAMILY, FC_WEIGHT, Fontconfig, Pattern};
use kanade_lock::{Backdrop, FontFile, Fonts, Image, Locker, Palette, Picture, Scene};
use kanade_runtime::{Color, LayerWindow, Monitor, Monitors, Rectangle};
use kanade_runtime::{MutexExt, service::Service};

use crate::clock::Note;
use crate::look::LockBackdrop;
use crate::sources::wallpaper;
use crate::{clock, config, theme};

use super::keyboard::Keyboard;
use super::who::Who;
use super::{Said, Status, locker};

/*
 * give `kanade-lock` each monitor's scene through a hidden window, even while unlocked, so locking
 * has a first frame ready; refresh it when its inputs change, including each minute
 */
pub fn scene(monitor: &Monitor) -> LayerWindow {
    if let Ok(locker) = locker() {
        locker.scene(&monitor.name, scened(monitor));
    }

    LayerWindow::new()
        .width(1.0)
        .height(1.0)
        .visible(false)
        .namespace("kanade-lock")
        .child(Rectangle::new().width(0.0).height(0.0))
}

// the scene of every output as it stands, for a lock about to be asked for
pub(super) fn hand(locker: &Locker) {
    for monitor in Monitors::read().all() {
        locker.scene(&monitor.name, scened(monitor));
    }
}

fn scened(monitor: &Monitor) -> Scene {
    let backdrop = config::get().lock_backdrop;

    // reading subscribes the scene to the wallpaper awww shows
    let wallpaper = (backdrop != LockBackdrop::Solid)
        .then(|| wallpaper::Shown::read().on(&monitor.name).cloned())
        .flatten();

    // light text over a wallpaper, as macOS's; the island's own over a solid color
    let roles = match &wallpaper {
        Some(_) => theme::ISLAND_DARK,
        None => theme::island(),
    };

    let backdrop = match wallpaper {
        Some(wallpaper) => Backdrop::Wallpaper {
            image: Image::new(wallpaper.path),
            blurred: backdrop == LockBackdrop::Blurred,
            shade: color(theme::lock_shade(
                wallpaper.light,
                backdrop == LockBackdrop::Dimmed,
            )),
            otherwise: color(roles.surface),
        },
        None => Backdrop::Solid(color(roles.surface)),
    };

    // reading subscribes the scene to what it says and who is signed in
    let said = Said::read().clone();
    let who = Who::read().clone();

    // what PAM said, ahead of the status: a prompt to touch a reader, or why it refused
    let (status, critical) = match &said.note {
        Some(Note::Info(text)) => (text.as_str(), false),
        Some(Note::Error(text)) => (text.as_str(), true),
        None => match said.status {
            Status::None => ("", false),
            Status::Checking => ("Checking…", false),
            Status::Sleeping => ("Locked for sleep", false),
            Status::Again => ("Enter your password again", false),
            Status::Wrong => ("Wrong password", true),
        },
    };

    // reading subscribes the scene to the layout in use
    let layout = Keyboard::read().label.clone();

    // the date and status are English, in the face
    let fonts = fonts_for(&who.name);

    // the clock is read, and with it the minute timer armed, only while a lock shows it
    let (date, time) = if said.locked {
        (
            clock::today().format("%A, %-d %B").to_string(),
            clock::now(config::on(&monitor.name).clock),
        )
    } else {
        Default::default()
    };

    Scene {
        backdrop,
        date,
        time,
        name: who.name,
        face: who.face.map(Image::new),
        status: String::from(status),
        critical,
        refused: said.wrong,
        layout,
        palette: Palette {
            text: color(roles.on_surface),
            muted: color(roles.on_surface_variant),
            critical: color(theme::SEMANTIC.critical),
            pill: color(theme::SEMANTIC.island_surface),
            rim: color(theme::ISLAND_DARK.outline),
        },
        fonts,
    }
}

fn color(color: Color) -> kanade_lock::Color {
    kanade_lock::Color::rgba(color.red(), color.green(), color.blue(), color.alpha())
}

/*
 * the shell's family (`theme::font`) in the weights the lock screen sets, found once. Unset uses
 * the vendored Open Sauce One, the same bytes as the shell's labels. The time is in Inter Display,
 * as SF Pro sets large text in its display cut, only when `appearance.font` is Inter
 */
fn fonts() -> &'static Fonts {
    static FONTS: OnceLock<Fonts> = OnceLock::new();

    FONTS.get_or_init(|| {
        let unset = config::get().appearance.font.is_none();
        if unset {
            crate::face::install();
        }

        let family = family();
        let fontconfig = OnceCell::new();
        let matched = |family: &str, weight| {
            fontconfig
                .get_or_init(Fontconfig::new)
                .as_ref()
                .and_then(|fontconfig| font(fontconfig, family, weight))
        };

        // fontconfig's weights, and the same as CSS's, which a variable font is set to. Unset draws
        // the vendored face; a weight it does not hold falls through rather than ending the lock
        let weighted = |style: &str, weight: (i32, f32)| {
            if unset && let Some(bytes) = crate::face::bytes(style) {
                return FontFile {
                    path: PathBuf::from(format!("embedded:{style}")),
                    index: 0,
                    weight: weight.1,
                    bytes: Some(bytes),
                };
            }

            matched(family, weight).unwrap_or_default()
        };

        let regular = weighted("Regular", (80, 400.0));
        let semibold = weighted("SemiBold", (180, 600.0));

        // Inter Display only for an explicit Inter, and only when that cut is installed
        let display = (!unset && family.eq_ignore_ascii_case("Inter"))
            .then(|| matched("Inter Display", (180, 600.0)))
            .flatten()
            .filter(|display| display.path != semibold.path || display.index != semibold.index)
            .unwrap_or_else(|| semibold.clone());

        Fonts {
            medium: weighted("Medium", (100, 500.0)),
            regular,
            semibold,
            display,
            fallback: None,
        }
    })
}

// the shell's family, as at the first lock screen: `appearance.font` takes a restart
fn family() -> &'static str {
    static FAMILY: OnceLock<String> = OnceLock::new();

    FAMILY.get_or_init(|| {
        config::get()
            .appearance
            .font
            .clone()
            .unwrap_or_else(|| String::from(theme::FONT))
    })
}

/*
 * the fonts, with a fallback for `text` beyond ASCII, which the face may lack, as a name in
 * another script: the face fontconfig likes best with all its characters, set to the weight of
 * each face it stands in for. The last one is kept
 */
fn fonts_for(text: &str) -> Fonts {
    static LAST: Mutex<Option<(String, Option<FontFile>)>> = Mutex::new(None);

    let mut fonts = fonts().clone();
    if text.is_ascii() {
        return fonts;
    }

    let mut last = LAST.locked();
    if let Some((kept, fallback)) = last.as_ref()
        && kept == text
    {
        fonts.fallback = fallback.clone();
        return fonts;
    }

    let fallback = Fontconfig::new().and_then(|fontconfig| {
        let mut characters = CharSet::new(&fontconfig).ok()?;
        for character in text.chars().filter(|character| !character.is_ascii()) {
            characters.add_char(character).ok()?;
        }

        let mut pattern = Pattern::new(&fontconfig).ok()?;
        pattern
            .add_string(FC_FAMILY, &CString::new(family()).ok()?)
            .ok()?;
        pattern.add_integer(FC_WEIGHT, 180).ok()?;
        pattern.add_charset(characters).ok()?;

        let found = pattern.font_match().ok()?;
        Some(FontFile {
            path: PathBuf::from(found.filename().ok()?),
            index: u32::try_from(found.face_index().ok()?).ok()?,
            weight: 0.0,
            bytes: None,
        })
    });

    *last = Some((String::from(text), fallback.clone()));
    fonts.fallback = fallback;
    fonts
}

/*
 * the file fontconfig matches `family` in `weight` to: its fallback for a family not installed,
 * except for Inter Display, which only Inter's own replaces. No file draws no text
 */
fn font(fontconfig: &Fontconfig, family: &str, (weight, css): (i32, f32)) -> Option<FontFile> {
    let mut pattern = Pattern::new(fontconfig).ok()?;
    pattern
        .add_string(FC_FAMILY, &CString::new(family).ok()?)
        .ok()?;
    pattern.add_integer(FC_WEIGHT, weight).ok()?;

    let found = pattern.font_match().ok()?;
    if family == "Inter Display"
        && !found
            .get_string(FC_FAMILY)
            .ok()?
            .eq_ignore_ascii_case(family)
    {
        return None;
    }

    Some(FontFile {
        path: PathBuf::from(found.filename().ok()?),
        index: u32::try_from(found.face_index().ok()?).ok()?,
        weight: css,
        bytes: None,
    })
}

// a wallpaper or face, as `kanade-lock` draws it
pub(super) fn decode(path: &Path, vector_side: u32) -> Option<Picture> {
    let (width, height, rgba) = wallpaper::decoded(path, vector_side as f32)?;

    Some(Picture {
        width,
        height,
        rgba,
    })
}
