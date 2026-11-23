use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use fontconfig::{CharSet, Fontconfig, Pattern, UnicodeCoverage};
use ttf_parser::Face;

use crate::Weight;
use crate::unpoisoned::MutexExt;

const MMAP_THRESHOLD: u64 = 64 * 1024;

mod mmap_file {
    #![allow(unsafe_code)]

    use std::fs::File;

    use rustix::mm::{MapFlags, ProtFlags, mmap};

    // Map a regular non-empty file read-only for the process lifetime; dropping `file` keeps the mapping.
    pub(super) fn map(file: &File, len: usize) -> std::io::Result<&'static [u8]> {
        // SAFETY: `ptr` is null so the kernel chooses a non-overlapping page-aligned mapping of `len`
        // readable bytes backed by `file`; `len <= isize::MAX` is verified by caller and never unmapped.
        let ptr = unsafe {
            mmap(
                std::ptr::null_mut(),
                len,
                ProtFlags::READ,
                MapFlags::PRIVATE,
                file,
                0,
            )
        }
        .map_err(std::io::Error::from)?;

        // SAFETY: `mmap` succeeded for `len` bytes with `ProtFlags::READ`, never unmapped for process lifetime.
        Ok(unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) })
    }
}

// asked in this order for letters the text's own font lacks, so symbols resolve before CJK
const FALLBACK_FAMILIES: [&str; 5] = [
    "Noto Sans",
    "Noto Sans Symbols",
    "Noto Sans Symbols 2",
    "DejaVu Sans",
    "Noto Sans CJK JP",
];

static DEFAULT_FAMILY: LazyLock<Mutex<String>> =
    LazyLock::new(|| Mutex::new(String::from("sans-serif")));

static LOADED: LazyLock<Mutex<HashMap<String, &'static Face<'static>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

// font files read from disk, cached forever so faces in the same file share the bytes
static FILES: LazyLock<Mutex<HashMap<PathBuf, &'static [u8]>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

// the font found for each letter, none when no installed font has it
static FALLBACKS: LazyLock<Mutex<HashMap<char, Option<&'static Face<'static>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub fn set_default(family: &str) {
    let mut default_family = DEFAULT_FAMILY.locked();

    *default_family = String::from(family);
}

// faces of one family kept in the binary. An unset `appearance.font` installs them; a set family
// does not, so it still resolves through fontconfig
struct Installed {
    family: String,
    faces: HashMap<String, &'static [u8]>,
}

static INSTALLED: LazyLock<Mutex<Option<Installed>>> = LazyLock::new(|| Mutex::new(None));

// `faces` are `(style, bytes)`, style as `Weight::style` names it (`"Regular"`, `"Medium"`, `"SemiBold"`)
pub fn install(family: &str, faces: &[(&str, &'static [u8])]) {
    let mut installed = INSTALLED.locked();
    let slot = installed.get_or_insert_with(|| Installed {
        family: String::from(family),
        faces: HashMap::new(),
    });

    if !slot.family.eq_ignore_ascii_case(family) {
        slot.family = String::from(family);
        slot.faces.clear();
    }

    for (style, bytes) in faces {
        slot.faces.insert(String::from(*style), *bytes);
    }
}

// the installed face of `family` in `style`, none when that family was not installed or that
// weight was not given
pub fn installed(family: &str, style: &str) -> Option<&'static [u8]> {
    let installed = INSTALLED.locked();
    let installed = installed.as_ref()?;

    if !installed.family.eq_ignore_ascii_case(family) {
        return None;
    }

    installed.faces.get(style).copied()
}

pub fn load_weighted(family: Option<&str>, weight: Weight) -> &'static Face<'static> {
    let family = match family {
        Some(family) => String::from(family),
        None => DEFAULT_FAMILY.locked().clone(),
    };

    // bold and regular are different files, so each weight is kept apart
    let key = format!("{family} {}", weight.style());

    let mut loaded = LOADED.locked();

    if let Some(font) = loaded.get(&key) {
        return font;
    }

    /*
     * fonts stay loaded until the program exits,
     * so leaking gives a reference that is valid forever
     */
    let font = Box::leak(Box::new(read(&family, weight)));

    loaded.insert(key, font);

    font
}

fn read(family: &str, weight: Weight) -> Face<'static> {
    // regular asks for no style, so plain text finds the same file it always did
    let style = match weight {
        Weight::Regular => None,
        other => Some(other.style()),
    };

    // an unset `appearance.font` is installed from the shell's bytes, ahead of fontconfig
    if let Some(face) = open_installed(family, weight) {
        return face;
    }

    // a set family, or a weight the install did not give: one that is not installed, or a broken
    // fontconfig, draws in a fallback rather than ending the shell
    if let Some(face) = open_family(family, style) {
        return face;
    }

    eprintln!("kanade: no font for {family:?}, drawing with sans-serif");

    open_family("sans-serif", style).unwrap_or_else(built_in)
}

// the installed face of this weight, none when `family` was not installed or the weight was not given
fn open_installed(family: &str, weight: Weight) -> Option<Face<'static>> {
    let bytes = installed(family, weight.style())?;

    Face::parse(bytes, 0).ok()
}

// the face fontconfig picks for a family, none when it cannot start or finds nothing it can open
fn open_family(family: &str, style: Option<&str>) -> Option<Face<'static>> {
    let fontconfig = Fontconfig::new()?;

    let found = fontconfig.find(family, style).ok()?;

    // a .ttc file holds several fonts, the index says which one
    let index = found.index.unwrap_or(0) as u32;

    open(&found.path, index)
}

// the font the fontconfig crate carries, so text draws even when no file can be read
fn built_in() -> Face<'static> {
    eprintln!("kanade: no font file to draw with, see appearance.font");

    Face::parse(&[], 0).expect("failed to parse the built-in font")
}

fn open(path: &Path, index: u32) -> Option<Face<'static>> {
    let bytes = read_file(path).ok()?;

    // fontconfig keeps a variable font's named style in the upper half, the file only knows the lower
    let face_index = index & 0xffff;

    Face::parse(bytes, face_index).ok()
}

/// Font file bytes kept for the process lifetime, shared with the runtime's text faces.
/// A failed read is returned to the caller and can be tried again.
pub fn read_file(path: &Path) -> std::io::Result<&'static [u8]> {
    let mut files = FILES.locked();

    if let Some(bytes) = files.get(path) {
        return Ok(*bytes);
    }

    let file = File::open(path)?;
    let meta = file.metadata()?;
    let len = meta.len();

    let bytes = if meta.is_file()
        && len >= MMAP_THRESHOLD
        && len <= isize::MAX as u64
        && let Ok(map_len) = usize::try_from(len)
        && let Ok(mapped) = mmap_file::map(&file, map_len)
    {
        drop(file);
        mapped
    } else {
        drop(file);
        Vec::leak(std::fs::read(path)?)
    };

    files.insert(path.to_path_buf(), bytes);

    Ok(bytes)
}

/*
 * the face that can draw this whole cluster: the text's own font when it has every letter, else
 * the fallback that has the first letter it lacks. A cluster is never split across faces, so a
 * combining mark or a joined emoji stays with the face that shapes it.
 */
pub fn face_for(font: &'static Face<'static>, cluster: &str) -> &'static Face<'static> {
    let mut missing = None;

    for letter in cluster.chars() {
        // joiners, variation selectors and controls ask no coverage of their own
        if letter.is_control() || letter.is_whitespace() || ignorable(letter) {
            continue;
        }

        if font.glyph_index(letter).is_none() {
            missing = Some(letter);

            break;
        }
    }

    let Some(letter) = missing else {
        return font;
    };

    // a letter no font has stays with the text's own face, which draws its placeholder box
    fallback(letter).unwrap_or(font)
}

// a letter that shapes the cluster around it without drawing anything of its own
fn ignorable(letter: char) -> bool {
    matches!(
        letter,
        '\u{00AD}'
            | '\u{034F}'
            | '\u{061C}'
            | '\u{17B4}'..='\u{17B5}'
            | '\u{180B}'..='\u{180F}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FEFF}'
    )
}

fn fallback(letter: char) -> Option<&'static Face<'static>> {
    let mut fallbacks = FALLBACKS.locked();

    if let Some(found) = fallbacks.get(&letter) {
        return *found;
    }

    let found = find_covering(letter);

    fallbacks.insert(letter, found);

    found
}

/*
 * fontconfig ranks having the letter above the family name, so any font
 * with it ties with noto; the first preferred fallback (Noto or listed in
 * `FALLBACK_FAMILIES`) that has it wins, any other font with it is kept
 * in case no preferred font has the letter
 */
fn is_preferred_family(family: &str) -> bool {
    family.starts_with("Noto") || FALLBACK_FAMILIES.contains(&family)
}

fn find_covering(letter: char) -> Option<&'static Face<'static>> {
    let fontconfig = Fontconfig::new()?;

    let mut pattern = Pattern::new(&fontconfig).ok()?;

    for family in FALLBACK_FAMILIES {
        let family = std::ffi::CString::new(family).ok()?;

        pattern.add_string(c"family", &family).ok()?;
    }

    let mut charset = CharSet::new(&fontconfig).ok()?;

    charset.add_char(letter).ok()?;

    pattern.add_charset(charset).ok()?;

    let candidates = pattern.sort_fonts(UnicodeCoverage::Trim).ok()?;

    let mut other = None;

    for candidate in candidates.iter() {
        let Ok(family) = candidate.get_string(c"family") else {
            continue;
        };

        let Ok(path) = candidate.filename() else {
            continue;
        };

        let index = candidate.face_index().unwrap_or(0) as u32;

        let preferred = is_preferred_family(family);

        // opening a font file is slow, so a second non-preferred font isn't tried
        if !preferred && other.is_some() {
            continue;
        }

        // a file fontconfig lists but nothing can parse, like a bitmap font, is passed over
        let Some(face) = load_file(path, index) else {
            continue;
        };

        // the fonts with the letter come first, so the first without it ends the search
        if face.glyph_index(letter).is_none() {
            break;
        }

        if preferred {
            return Some(face);
        }

        other = Some(face);
    }

    other
}

fn load_file(path: &str, index: u32) -> Option<&'static Face<'static>> {
    let key = format!("{path} {index}");

    let mut loaded = LOADED.locked();

    if let Some(face) = loaded.get(&key) {
        return Some(face);
    }

    let face = Box::leak(Box::new(open(Path::new(path), index)?));

    loaded.insert(key, face);

    Some(face)
}

#[cfg(test)]
mod tests {
    use super::*;

    // `appearance.font` is the user's: a family that is not installed draws in a fallback
    #[test]
    fn a_family_that_is_not_installed_still_gives_a_font() {
        let face = read("No Such Family For Kanade", Weight::Regular);

        assert!(face.units_per_em() > 0);
        assert!(face.glyph_index('a').is_some());
    }

    // font files are read once and cached, so multiple faces in one file share the slice
    #[test]
    fn opening_the_same_font_file_reuses_the_same_bytes() {
        let fontconfig = Fontconfig::new().expect("fontconfig should be available");
        let found = fontconfig
            .find("sans-serif", None)
            .expect("sans-serif font should exist");
        let path = &found.path;

        let first = open(path, 0).expect("first face should open");
        let second = open(path, 0).expect("second face should open");

        assert!(std::ptr::eq(first.raw_face().data, second.raw_face().data));

        let cached = crate::font_file_bytes(&found.path).expect("cached bytes should exist");
        assert!(std::ptr::eq(first.raw_face().data, cached));

        if ttf_parser::fonts_in_collection(first.raw_face().data).unwrap_or(0) > 1 {
            let other = open(path, 1).expect("second face in collection should open");
            assert!(std::ptr::eq(first.raw_face().data, other.raw_face().data));
        }
    }

    #[test]
    fn fallback_families_are_preferred_over_later_cjk_candidates() {
        assert!(is_preferred_family("DejaVu Sans"));
        assert!(is_preferred_family("Noto Sans Symbols"));
        assert!(!is_preferred_family("Some Other Font"));

        let Some(fontconfig) = Fontconfig::new() else {
            return;
        };
        let Ok(cjk) = fontconfig.find("Noto Sans CJK JP", None) else {
            return;
        };
        let Ok(dejavu) = fontconfig.find("DejaVu Sans", None) else {
            return;
        };
        let Some(dejavu_face) = open(&dejavu.path, 0) else {
            return;
        };
        if dejavu_face.glyph_index('≠').is_none() {
            return;
        }
        let Ok(cjk_bytes) = read_file(&cjk.path) else {
            return;
        };

        let picked = find_covering('≠').expect("fallback font should cover ≠");
        assert!(
            !std::ptr::eq(picked.raw_face().data, cjk_bytes),
            "expected DejaVu Sans (or earlier symbol fallback) ahead of Noto Sans CJK JP"
        );
    }

    #[test]
    fn large_font_file_maps_exact_bytes_and_caches_pointer() {
        struct RemoveOnDrop(PathBuf);
        impl Drop for RemoveOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }

        let path =
            std::env::temp_dir().join(format!("kanade-font-mmap-{}.bin", std::process::id()));
        let _cleanup = RemoveOnDrop(path.clone());

        let expected: Vec<u8> = (0..(MMAP_THRESHOLD as usize + 1234))
            .map(|i| (i.wrapping_mul(31) & 0xff) as u8)
            .collect();
        std::fs::write(&path, &expected).expect("write temp font file");

        let first = read_file(&path).expect("first read_file should map temp file");
        assert_eq!(first, expected.as_slice());

        let second = read_file(&path).expect("second read_file should hit cache");
        assert!(std::ptr::eq(first, second));
    }
}
