use std::collections::HashMap;

use ttf_parser::Face;
use vello::wgpu::{
    Device, Extent3d, Origin3d, Queue, TexelCopyBufferLayout, TexelCopyTextureInfo, Texture,
    TextureAspect, TextureDescriptor, TextureDimension, TextureFormat, TextureUsages,
};

use crate::graphics::letter;

const INITIAL_SIZE: u32 = 256;
const MAX_SIZE: u32 = 1024;

// a gap between letters, so none reads a neighbour's pixels
const PADDING: u32 = 1;

// where one letter's pixels are in the atlas, and where they sit from the pen on the baseline
#[derive(Clone, Copy)]
pub struct Letter {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub left: f32,
    pub top: f32,
}

// what asking for a letter came to
pub enum Placement {
    // its pixels are in the atlas
    Letter(Letter),

    // it has none, like a space
    Nothing,

    /*
     * it needs the atlas to start over, which it may not while letters it holds are still waiting
     * to be drawn: the caller draws what it gathered, then asks again
     */
    Overflow,
}

// the face, the letter and its size in pixels
type Key = (usize, u16, u32);

/*
 * the rows letters fill: where the next one goes, and whether the atlas has to start over to hold
 * it. Drawing over what waits to be drawn is the one thing it may not do, so `may_start_over` decides
 */
#[derive(Default)]
struct Rows {
    // the row being filled: its top, how far along it is and its tallest letter
    top: u32,
    x: u32,
    height: u32,
}

// where a letter went, and whether the atlas started over to hold it
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Spot {
    x: u32,
    y: u32,
    started_over: bool,
}

impl Rows {
    // where a letter goes, none when it needs the atlas to start over and that is not allowed yet
    fn place(&mut self, width: u32, height: u32, may_start_over: bool, size: u32) -> Option<Spot> {
        // a letter too wide for what is left of the row takes the next one
        let wraps = self.x != 0 && self.x + width + PADDING > size;

        let (top, height_so_far) = if wraps {
            (self.top + self.height + PADDING, 0)
        } else {
            (self.top, self.height)
        };

        /*
         * a letter with no place left waits for one, so the rows stay where they are: moving them
         * on for a letter that was never placed would lose the room this row still has
         */
        if top + height + PADDING > size {
            if !may_start_over {
                return None;
            }

            *self = Rows::default();

            return self.place(width, height, false, size).map(|spot| Spot {
                started_over: true,
                ..spot
            });
        }

        if wraps {
            self.top = top;
            self.x = 0;
            self.height = height_so_far;
        }

        let spot = Spot {
            x: self.x,
            y: self.top,
            started_over: false,
        };

        self.x += width + PADDING;
        self.height = self.height.max(height);

        Some(spot)
    }
}

// returns `None` (`Overflow`) when quads still read the existing texture; otherwise `(spot, grew)`
fn place_or_grow(
    size: &mut u32,
    rows: &mut Rows,
    width: u32,
    height: u32,
    has_texture: bool,
    reads: bool,
) -> Option<(Spot, bool)> {
    if width + PADDING > *size || height + PADDING > *size {
        if has_texture && reads {
            return None;
        }

        while (width + PADDING > *size || height + PADDING > *size) && *size < MAX_SIZE {
            *size = (*size * 2).min(MAX_SIZE);
        }

        *rows = Rows::default();

        return rows
            .place(width, height, false, *size)
            .map(|spot| (spot, true));
    }

    if let Some(spot) = rows.place(width, height, false, *size) {
        return Some((spot, false));
    }

    if has_texture && reads {
        return None;
    }

    if *size < MAX_SIZE {
        *size = (*size * 2).min(MAX_SIZE);
        *rows = Rows::default();

        return rows
            .place(width, height, false, *size)
            .map(|spot| (spot, true));
    }

    rows.place(width, height, true, *size)
        .map(|spot| (spot, false))
}

/*
 * every letter drawn so far, in one texture of coverage values; letters fill
 * it in rows, and a full atlas starts over empty and fills again from what is shown
 */
pub struct Atlas {
    /*
     * made when the first letter needs a place, so a window that draws no text, like the ones
     * that only reserve room or take gestures, holds no megabyte of it
     */
    texture: Option<Texture>,

    // what an atlas with no texture binds instead: one texel, since a pass binds an atlas anyway
    blank: Texture,

    letters: HashMap<Key, Option<Letter>>,

    size: u32,
    rows: Rows,
}

impl Atlas {
    pub fn new(device: &Device) -> Self {
        let blank = device.create_texture(&TextureDescriptor {
            label: None,
            size: Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format: TextureFormat::R8Unorm,
            usage: TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });

        Self {
            texture: None,
            blank,
            letters: HashMap::new(),
            size: INITIAL_SIZE,
            rows: Rows::default(),
        }
    }

    pub fn texture(&self) -> &Texture {
        self.texture.as_ref().unwrap_or(&self.blank)
    }

    pub(super) fn reset_cold(&mut self) {
        if self.size > INITIAL_SIZE {
            self.size = INITIAL_SIZE;
            self.texture = None;
            self.letters.clear();
            self.letters.shrink_to_fit();
            self.rows = Rows::default();
        }
    }

    fn start(&mut self, device: &Device) -> &Texture {
        let size = self.size;
        self.texture.get_or_insert_with(|| {
            device.create_texture(&TextureDescriptor {
                label: None,
                size: Extent3d {
                    width: size,
                    height: size,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: TextureDimension::D2,
                format: TextureFormat::R8Unorm,
                usage: TextureUsages::TEXTURE_BINDING | TextureUsages::COPY_DST,
                view_formats: &[],
            })
        })
    }

    /*
     * one letter's place in the atlas, its pixels written there; when `reads` is true, the caller
     * must draw gathered quads before restarting the atlas, or their texels will be overwritten
     */
    pub fn letter(
        &mut self,
        device: &Device,
        queue: &Queue,
        face: &'static Face<'static>,
        id: u16,
        size: f32,
        reads: bool,
    ) -> Placement {
        let key = (std::ptr::from_ref(face) as usize, id, size.to_bits());

        if let Some(letter) = self.letters.get(&key) {
            return match letter {
                Some(letter) => Placement::Letter(*letter),
                None => Placement::Nothing,
            };
        }

        let Some(pixels) = letter::rasterize(face, id, size) else {
            self.letters.insert(key, None);

            return Placement::Nothing;
        };

        let (width, height) = (pixels.width, pixels.height);

        // too big for the atlas at all; it has no place now and none later either
        if width + PADDING > MAX_SIZE || height + PADDING > MAX_SIZE {
            self.letters.insert(key, None);

            return Placement::Nothing;
        }

        let Some((spot, grew)) = place_or_grow(
            &mut self.size,
            &mut self.rows,
            width,
            height,
            self.texture.is_some(),
            reads,
        ) else {
            return Placement::Overflow;
        };

        // growing or starting over drops/overwrites every letter placed before; blank ones hold no pixels
        if grew {
            self.texture = None;
        }
        if grew || spot.started_over {
            self.letters.retain(|_, letter| letter.is_none());
        }

        let (x, y) = (spot.x, spot.y);

        let texture = self.start(device);

        let target = TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: Origin3d { x, y, z: 0 },
            aspect: TextureAspect::All,
        };

        let layout = TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(width),
            rows_per_image: Some(height),
        };

        let extent = Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };

        queue.write_texture(target, &pixels.coverage, layout, extent);

        let letter = Letter {
            x,
            y,
            width,
            height,
            left: pixels.left,
            top: pixels.top,
        };

        self.letters.insert(key, Some(letter));

        Placement::Letter(letter)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_SIZE: u32 = MAX_SIZE;

    // a full atlas: every row filled, so the next letter has nowhere to go
    fn full(size: u32) -> Rows {
        Rows {
            top: size - (1 + PADDING),
            x: 0,
            height: 1,
        }
    }

    /*
     * a letter that needs the atlas to start over waits for the quads reading it: starting over
     * draws over the texels they name, so it only happens once nothing reads them
     */
    #[test]
    fn starting_over_waits_for_what_reads_the_atlas() {
        let mut rows = full(TEST_SIZE);

        assert!(
            rows.place(4, 4, false, TEST_SIZE).is_none(),
            "a full atlas was drawn over while quads read it"
        );

        assert_eq!(
            rows.place(4, 4, true, TEST_SIZE)
                .map(|spot| (spot.x, spot.y, spot.started_over)),
            Some((0, 0, true)),
            "a full atlas with nothing reading it never started over"
        );
    }

    // letters fill a row side by side, the next drops below the tallest of them
    #[test]
    fn a_row_fills_across_then_down() {
        let mut rows = Rows::default();

        let at = |x, y, started_over| Some(Spot { x, y, started_over });

        assert_eq!(rows.place(10, 12, false, TEST_SIZE), at(0, 0, false));
        assert_eq!(
            rows.place(10, 5, false, TEST_SIZE),
            at(10 + PADDING, 0, false)
        );
        assert_eq!(
            rows.place(10, 7, false, TEST_SIZE),
            at(2 * (10 + PADDING), 0, false)
        );
        assert_eq!(
            rows.place(TEST_SIZE, 7, false, TEST_SIZE),
            at(0, 12 + PADDING, false)
        );
    }

    // a letter wider than what is left of the row starts the next one, wasting none of the row
    #[test]
    fn a_letter_too_wide_for_the_row_starts_the_next_one() {
        let mut rows = Rows::default();

        let at = |x, y, started_over| Some(Spot { x, y, started_over });

        assert_eq!(rows.place(1000, 10, false, TEST_SIZE), at(0, 0, false));
        assert_eq!(
            rows.place(100, 5, false, TEST_SIZE),
            at(0, 10 + PADDING, false)
        );
    }

    // a letter with no place left leaves the rows as they were, so the room this row has is kept
    #[test]
    fn a_letter_that_waits_moves_no_row() {
        let mut rows = full(TEST_SIZE);

        assert!(rows.place(4, 4, false, TEST_SIZE).is_none());

        assert_eq!(
            (rows.top, rows.x, rows.height),
            (TEST_SIZE - (1 + PADDING), 0, 1)
        );
    }

    #[test]
    fn atlas_grows_on_demand_and_respects_reads_contract() {
        let mut size = INITIAL_SIZE;
        let mut rows = full(size);

        // while quads still read the existing 256px texture, overflow leaves size & rows intact
        assert!(place_or_grow(&mut size, &mut rows, 16, 16, true, true).is_none());
        assert_eq!(size, INITIAL_SIZE);
        assert_eq!(
            (rows.top, rows.x, rows.height),
            (size - (1 + PADDING), 0, 1)
        );

        // once flushed (`reads == false`), atlas doubles 256 -> 512 and places at (0, 0)
        let (spot, grew) =
            place_or_grow(&mut size, &mut rows, 16, 16, true, false).expect("should grow to 512");
        assert!(grew);
        assert_eq!(size, 512);
        assert_eq!(
            spot,
            Spot {
                x: 0,
                y: 0,
                started_over: false
            }
        );

        // a glyph wider than 512 defers when reads == true, then doubles 512 -> 1024 when flushed
        assert!(place_or_grow(&mut size, &mut rows, 600, 16, true, true).is_none());
        assert_eq!(size, 512);
        let (spot, grew) =
            place_or_grow(&mut size, &mut rows, 600, 16, true, false).expect("should grow to 1024");
        assert!(grew);
        assert_eq!(size, MAX_SIZE);
        assert_eq!(
            spot,
            Spot {
                x: 0,
                y: 0,
                started_over: false
            }
        );

        // at MAX_SIZE, full rows defer when reads == true and wrap when reads == false
        let mut rows = full(MAX_SIZE);
        assert!(place_or_grow(&mut size, &mut rows, 16, 16, true, true).is_none());
        let (spot, grew) = place_or_grow(&mut size, &mut rows, 16, 16, true, false)
            .expect("should wrap at MAX_SIZE");
        assert!(!grew);
        assert_eq!(size, MAX_SIZE);
        assert_eq!(
            spot,
            Spot {
                x: 0,
                y: 0,
                started_over: true
            }
        );
    }
}
