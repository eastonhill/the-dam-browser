//! Font families: maps CSS `font-family` lists to the fonts installed on the
//! system (indexed by their real family names) and to registered web fonts,
//! loads faces on demand, and finds fallback fonts for characters the chosen
//! face lacks.

use crate::{Face, FontKind, TextRenderer, load_system_font};
use slop_font::{FaceInfo, Font, FontError};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

/// Installed families that can stand in for a CSS family name, best first.
/// Generic families list common fonts of every platform.
const ALIASES: &[(&[&str], &[&str])] = &[
    (
        &["serif", "ui-serif"],
        &[
            "times new roman", "liberation serif", "tinos", "times", "dejavu serif", "noto serif", "nimbus roman",
            "georgia", "freeserif",
        ],
    ),
    (
        &["sans-serif", "ui-sans-serif"],
        &[
            "arial", "liberation sans", "arimo", "helvetica", "dejavu sans", "noto sans", "segoe ui", "nimbus sans",
            "freesans", "verdana",
        ],
    ),
    (
        &["system-ui", "-apple-system", "blinkmacsystemfont", "ui-rounded"],
        &[
            "segoe ui", "sf pro text", "helvetica neue", "ubuntu", "cantarell", "noto sans", "roboto", "dejavu sans",
            "liberation sans", "arial",
        ],
    ),
    (
        &["monospace", "ui-monospace"],
        &[
            "consolas", "menlo", "dejavu sans mono", "liberation mono", "cousine", "noto sans mono", "noto mono",
            "courier new", "nimbus mono ps", "freemono", "courier",
        ],
    ),
    (
        &["cursive"],
        &["comic sans ms", "apple chancery", "comic neue", "z003", "urw chancery l", "segoe script", "dejavu serif"],
    ),
    (&["fantasy"], &["impact", "papyrus", "luminari", "urw gothic", "dejavu sans", "arial"]),
    (&["math"], &["cambria math", "stix two math", "latin modern math", "noto sans math", "dejavu serif"]),
    (&["emoji"], &["segoe ui emoji", "apple color emoji", "noto color emoji", "noto emoji"]),
    (&["arial"], &["liberation sans", "arimo", "helvetica", "nimbus sans", "albany"]),
    (&["helvetica", "helvetica neue"], &["arial", "liberation sans", "arimo", "nimbus sans", "helvetica"]),
    (&["times new roman", "times"], &["times new roman", "liberation serif", "tinos", "nimbus roman", "times"]),
    (
        &["courier new", "courier"],
        &["courier new", "liberation mono", "cousine", "nimbus mono ps", "courier", "dejavu sans mono"],
    ),
    (&["segoe ui", "segoe ui variable"], &["segoe ui", "noto sans", "ubuntu", "cantarell", "dejavu sans", "liberation sans"]),
    (&["verdana", "bitstream vera sans"], &["dejavu sans", "bitstream vera sans", "verdana"]),
    (&["tahoma", "geneva"], &["tahoma", "dejavu sans", "liberation sans"]),
    (&["georgia"], &["gelasio", "dejavu serif", "liberation serif"]),
    (&["cambria"], &["caladea", "liberation serif"]),
    (&["calibri"], &["carlito", "liberation sans"]),
    (&["palatino", "palatino linotype", "book antiqua"], &["palatino linotype", "palatino", "p052", "urw palladio l"]),
    (&["consolas", "lucida console"], &["consolas", "inconsolata", "dejavu sans mono", "liberation mono"]),
    (&["menlo", "monaco", "sf mono", "sfmono-regular"], &["menlo", "dejavu sans mono", "liberation mono"]),
    (&["comic sans ms", "comic sans"], &["comic sans ms", "comic neue"]),
    (&["trebuchet ms", "trebuchet"], &["trebuchet ms", "dejavu sans"]),
    (&["nimbus sans l"], &["nimbus sans"]),
    (&["nimbus roman no9 l"], &["nimbus roman"]),
];

fn aliases(name: &str) -> &'static [&'static str] {
    ALIASES.iter().find(|(names, _)| names.contains(&name)).map_or(&[], |(_, families)| families)
}

fn is_generic(name: &str) -> bool {
    matches!(
        name,
        "serif" | "sans-serif" | "monospace" | "cursive" | "fantasy" | "system-ui" | "ui-serif" | "ui-sans-serif"
            | "ui-monospace" | "ui-rounded" | "math" | "emoji" | "-apple-system" | "blinkmacsystemfont"
    )
}

/// Families tried first, in this order, for characters the page's font lacks.
const FALLBACK_FIRST: &[&str] = &[
    "dejavu sans", "liberation sans", "noto sans", "arial", "segoe ui", "helvetica", "tahoma", "arial unicode ms",
    "noto sans cjk jp", "noto sans cjk sc", "noto sans cjk kr", "yu gothic", "meiryo", "ms gothic",
    "microsoft yahei", "simsun", "malgun gothic", "hiragino sans", "pingfang sc", "droid sans fallback",
    "noto sans symbols", "noto sans symbols2", "noto sans symbols 2", "noto sans math", "segoe ui symbol",
    "apple symbols", "symbola", "dejavu serif", "freeserif", "freesans", "opensymbol", "noto music",
    "noto sans arabic", "noto naskh arabic", "noto sans hebrew", "noto sans devanagari", "noto sans thai",
    "noto sans armenian", "noto sans georgian", "noto sans bengali", "noto sans tamil", "noto sans ethiopic",
];

/// Colour emoji fonts, tried first for characters shown as emoji by default.
const FALLBACK_EMOJI: &[&str] =
    &["noto color emoji", "apple color emoji", "segoe ui emoji", "twemoji mozilla", "emojione color", "joypixels"];

/// Whether `c` is drawn as a (colour) emoji by default, rather than as text
/// (Unicode's Emoji_Presentation property, approximately).
fn is_emoji_presentation(c: char) -> bool {
    matches!(
        c as u32,
        0x1F1E6..=0x1F1FF
            | 0x1F300..=0x1F64F
            | 0x1F680..=0x1F6FF
            | 0x1F7E0..=0x1F7EB
            | 0x1F900..=0x1F9FF
            | 0x1FA70..=0x1FAFF
            | 0x231A
            | 0x231B
            | 0x23E9..=0x23EC
            | 0x23F0
            | 0x23F3
            | 0x25FD
            | 0x25FE
            | 0x2614
            | 0x2615
            | 0x2648..=0x2653
            | 0x267F
            | 0x2693
            | 0x26A1
            | 0x26AA
            | 0x26AB
            | 0x26BD
            | 0x26BE
            | 0x26C4
            | 0x26C5
            | 0x26CE
            | 0x26D4
            | 0x26EA
            | 0x26F2
            | 0x26F3
            | 0x26F5
            | 0x26FA
            | 0x26FD
            | 0x2705
            | 0x270A
            | 0x270B
            | 0x2728
            | 0x274C
            | 0x274E
            | 0x2753..=0x2755
            | 0x2757
            | 0x2795..=0x2797
            | 0x27B0
            | 0x27BF
            | 0x2B1B
            | 0x2B1C
            | 0x2B50
            | 0x2B55
    )
}

/// Tried before [`FALLBACK_FIRST`] when the page's font is monospaced.
const FALLBACK_MONOSPACE: &[&str] =
    &["dejavu sans mono", "liberation mono", "noto sans mono", "consolas", "courier new", "noto sans mono cjk jp"];

/// One face of an installed font file.
struct SystemFace {
    path: Arc<PathBuf>,
    info: FaceInfo,
    /// Code point ranges of its `cmap`, read on first use.
    coverage: Option<Vec<(u32, u32)>>,
    /// The loaded font; `Some(None)` if it could not be loaded.
    loaded: Option<Option<Arc<Face>>>,
}

/// The index of installed fonts, built lazily on first use and shared by
/// the library and every [`TextRenderer`] that may need a fallback font.
pub(crate) struct SystemFonts {
    dirs: Vec<PathBuf>,
    scanned: bool,
    faces: Vec<SystemFace>,
    /// Lower-case family name to faces.
    families: HashMap<String, Vec<usize>>,
    /// Every family, in the order fallback tries them.
    fallback_order: Vec<String>,
    /// (character, bold, italic, monospace) to the face that draws it.
    fallback_cache: HashMap<(char, bool, bool, bool), Option<usize>>,
    /// Variable faces instantiated at another weight: (face, bold).
    instances: HashMap<(usize, bool), Arc<Face>>,
}

/// A variable font's instance at the weight asked for (400 or 700 on its
/// `wght` axis), or the face itself.
fn at_weight(face: Arc<Face>, bold: bool) -> Arc<Face> {
    let weight = if bold { 700 } else { 400 };
    if face.font.weight() == weight || !face.font.has_axis(b"wght") {
        return face;
    }
    Arc::new(Face::new(face.font.instance(&[(*b"wght", weight as f32)])))
}

/// Callback installed in a sandboxed renderer process so on-demand system font
/// files are fetched through the privileged browser broker instead of opening
/// paths on disk directly.
pub type FontFileBroker = Arc<dyn Fn(&Path) -> Option<Vec<u8>> + Send + Sync>;

static FONT_FILE_BROKER: std::sync::OnceLock<FontFileBroker> = std::sync::OnceLock::new();

/// Install a process-wide font file broker (called once by a sandboxed renderer).
pub fn set_font_file_broker(broker: FontFileBroker) {
    let _ = FONT_FILE_BROKER.set(broker);
}

fn read_font_bytes(path: &Path) -> Option<Vec<u8>> {
    if let Some(broker) = FONT_FILE_BROKER.get() {
        broker(path)
    } else {
        std::fs::read(path).ok()
    }
}

/// System directories searched for installed font files.
pub fn system_font_dirs() -> Vec<PathBuf> {
    default_font_dirs()
}

fn default_font_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let env = |name: &str| std::env::var_os(name).map(PathBuf::from);
    if let Some(windir) = env("WINDIR") {
        dirs.push(windir.join("Fonts"));
    }
    if let Some(local) = env("LOCALAPPDATA") {
        dirs.push(local.join("Microsoft").join("Windows").join("Fonts"));
    }
    for dir in ["/System/Library/Fonts", "/Library/Fonts", "/usr/share/fonts", "/usr/local/share/fonts"] {
        dirs.push(PathBuf::from(dir));
    }
    if let Some(home) = env("HOME") {
        dirs.push(home.join("Library").join("Fonts"));
        dirs.push(home.join(".fonts"));
        dirs.push(home.join(".local").join("share").join("fonts"));
    }
    dirs
}

/// Read `len` bytes at `offset`, refusing absurd sizes.
fn read_at(file: &mut std::fs::File, offset: u64, len: usize) -> Option<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    if len > 8 << 20 {
        return None;
    }
    let mut buf = vec![0; len];
    file.seek(SeekFrom::Start(offset)).ok()?;
    file.read_exact(&mut buf).ok()?;
    Some(buf)
}

impl SystemFonts {
    fn new(dirs: Vec<PathBuf>) -> Self {
        SystemFonts {
            dirs,
            scanned: false,
            faces: Vec::new(),
            families: HashMap::new(),
            fallback_order: Vec::new(),
            fallback_cache: HashMap::new(),
            instances: HashMap::new(),
        }
    }

    /// Face `id`, at the weight asked for when it is a variable font.
    fn load_weighted(&mut self, id: usize, bold: bool) -> Option<Arc<Face>> {
        let face = self.load(id)?;
        if !face.font.has_axis(b"wght") {
            return Some(face);
        }
        Some(self.instances.entry((id, bold)).or_insert_with(|| at_weight(face, bold)).clone())
    }

    /// Index the font directories. Only each file's table directory and its
    /// `name`, `OS/2`, `head` and `post` tables are read.
    fn scan(&mut self) {
        if self.scanned {
            return;
        }
        self.scanned = true;
        let mut files = Vec::new();
        for dir in &self.dirs {
            collect_font_files(dir, 0, &mut files);
        }
        files.sort();
        files.dedup();
        for path in files {
            let Ok(mut file) = std::fs::File::open(&path) else { continue };
            let infos = slop_font::scan_faces(&mut |offset, len| read_at(&mut file, offset, len));
            let path = Arc::new(path);
            for info in infos {
                let id = self.faces.len();
                let mut names = vec![info.family.to_lowercase()];
                names.extend(info.legacy_family.as_ref().map(|f| f.to_lowercase()));
                for name in names {
                    self.families.entry(name).or_default().push(id);
                }
                self.faces.push(SystemFace { path: path.clone(), info, coverage: None, loaded: None });
            }
        }

        // Fallback order: the well-known wide-coverage fonts, then everything
        // else (Noto Sans before Noto Serif before the rest), and fonts
        // without drawable outlines (colour emoji) last.
        let mut rest: Vec<(u8, &String)> = self
            .families
            .iter()
            .filter(|(name, _)| !FALLBACK_FIRST.contains(&name.as_str()))
            .map(|(name, faces)| {
                let rank = if !faces.iter().any(|&f| self.faces[f].info.has_outlines) {
                    3
                } else if name.starts_with("noto sans") {
                    0
                } else if name.starts_with("noto") {
                    1
                } else {
                    2
                };
                (rank, name)
            })
            .collect();
        rest.sort();
        let first = FALLBACK_FIRST.iter().filter(|f| self.families.contains_key(**f)).map(|f| f.to_string());
        self.fallback_order = first.chain(rest.into_iter().map(|(_, name)| name.clone())).collect();
    }

    fn has_family(&mut self, name: &str) -> bool {
        self.scan();
        self.families.contains_key(name)
    }

    /// The faces of a family, nearest style first.
    fn faces_by_match(&mut self, family: &str, bold: bool, italic: bool) -> Vec<usize> {
        self.scan();
        let mut faces = self.families.get(family).cloned().unwrap_or_default();
        let target: i32 = if bold { 700 } else { 400 };
        faces.sort_by_key(|&f| {
            let info = &self.faces[f].info;
            let weight = info.weight as i32 - target;
            // A lighter face than asked for is a worse match than a heavier one.
            let weight = if weight < 0 { -weight * 2 } else { weight };
            (!info.has_outlines, info.italic != italic, (info.stretch as i32 - 5).abs(), weight)
        });
        faces
    }

    fn load(&mut self, id: usize) -> Option<Arc<Face>> {
        let face = &mut self.faces[id];
        if face.loaded.is_none() {
            let font = read_font_bytes(&face.path).and_then(|d| Font::from_collection(d, face.info.index).ok());
            face.loaded = Some(font.map(|f| Arc::new(Face::new(f))));
        }
        face.loaded.clone().flatten()
    }

    /// The best loadable face of a family.
    fn load_family(&mut self, family: &str, bold: bool, italic: bool) -> Option<Arc<Face>> {
        self.faces_by_match(family, bold, italic).into_iter().find_map(|id| self.load_weighted(id, bold))
    }

    fn covers(&mut self, id: usize, c: char) -> bool {
        let face = &mut self.faces[id];
        let coverage = face.coverage.get_or_insert_with(|| {
            let (offset, len) = face.info.cmap;
            if let Some(broker) = FONT_FILE_BROKER.get() {
                broker(&face.path)
                    .and_then(|bytes| {
                        let start = usize::try_from(offset).ok()?;
                        let end = start.checked_add(len as usize)?;
                        bytes.get(start..end).map(slop_font::cmap_coverage)
                    })
                    .unwrap_or_default()
            } else {
                std::fs::File::open(&*face.path)
                    .ok()
                    .and_then(|mut file| read_at(&mut file, offset, len as usize))
                    .map(|cmap| slop_font::cmap_coverage(&cmap))
                    .unwrap_or_default()
            }
        });
        let cp = c as u32;
        let i = coverage.partition_point(|&(_, end)| end < cp);
        coverage.get(i).is_some_and(|&(start, _)| start <= cp)
    }

    /// A face of another family that has a glyph for `c`.
    fn fallback(&mut self, c: char, bold: bool, italic: bool, monospace: bool) -> Option<Arc<Face>> {
        self.scan();
        let key = (c, bold, italic, monospace);
        if let Some(&cached) = self.fallback_cache.get(&key) {
            return cached.and_then(|id| self.load_weighted(id, bold));
        }
        let first: &[&str] = if monospace { FALLBACK_MONOSPACE } else { &[] };
        let emoji: &[&str] = if is_emoji_presentation(c) { FALLBACK_EMOJI } else { &[] };
        let order: Vec<String> =
            emoji.iter().chain(first).map(|f| f.to_string()).chain(self.fallback_order.iter().cloned()).collect();
        let mut found = None;
        for family in &order {
            let Some(&id) = self.faces_by_match(family, bold, italic).first() else { continue };
            if !self.covers(id, c) {
                continue;
            }
            if self.load(id).is_some_and(|face| face.font.has_glyph(c)) {
                found = Some(id);
                break;
            }
        }
        self.fallback_cache.insert(key, found);
        found.and_then(|id| self.load_weighted(id, bold))
    }
}

fn collect_font_files(dir: &Path, depth: u32, out: &mut Vec<PathBuf>) {
    if depth > 8 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        // `metadata` follows symbolic links, which font directories are full of.
        let Ok(meta) = std::fs::metadata(&path) else { continue };
        if meta.is_dir() {
            collect_font_files(&path, depth + 1, out);
        } else if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| ["ttf", "otf", "ttc", "otc"].iter().any(|x| e.eq_ignore_ascii_case(x)))
        {
            out.push(path);
        }
    }
}

fn lock(system: &Mutex<SystemFonts>) -> MutexGuard<'_, SystemFonts> {
    system.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Where a [`TextRenderer`] gets fonts for characters its own font lacks.
#[derive(Clone)]
pub(crate) struct Fallback {
    system: Arc<Mutex<SystemFonts>>,
    bold: bool,
    italic: bool,
    monospace: bool,
}

impl Fallback {
    pub(crate) fn find(&self, c: char) -> Option<Arc<Face>> {
        lock(&self.system).fallback(c, self.bold, self.italic, self.monospace)
    }
}

/// Index into the library's family table.
pub type FamilyId = usize;

/// Which face to draw with.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FontKey {
    pub family: FamilyId,
    pub bold: bool,
    pub italic: bool,
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum Source {
    /// An installed family, by lower-case name.
    System(String),
    /// A family registered with [`FontLibrary::add_web_font`].
    Web(String),
    /// Nothing matched and nothing is indexed: any font that can be found.
    LastResort,
}

struct WebFace {
    bold: bool,
    italic: bool,
    face: Arc<Face>,
}

pub struct FontLibrary {
    system: Arc<Mutex<SystemFonts>>,
    /// Indexed by [`FamilyId`]; only ever grows, so keys stay valid.
    families: Vec<Source>,
    family_ids: HashMap<Source, FamilyId>,
    /// CSS `font-family` list to family. Cleared when a web font arrives.
    resolved: HashMap<String, FamilyId>,
    faces: HashMap<FontKey, TextRenderer>,
    web: HashMap<String, Vec<WebFace>>,
}

impl Default for FontLibrary {
    fn default() -> Self {
        Self::new()
    }
}

fn normalize(name: &str) -> String {
    name.trim().trim_matches(['"', '\'']).trim().to_lowercase()
}

impl FontLibrary {
    /// A library over the system's font directories, which are indexed the
    /// first time a font is asked for. Every such library in the process
    /// shares one index and the faces loaded through it: each page, frame
    /// and script host makes its own library, and indexing every installed
    /// font file again (and loading the faces again) cost each 100-250 ms.
    pub fn new() -> Self {
        static SYSTEM: std::sync::OnceLock<Arc<Mutex<SystemFonts>>> = std::sync::OnceLock::new();
        let system = SYSTEM.get_or_init(|| Arc::new(Mutex::new(SystemFonts::new(default_font_dirs())))).clone();
        FontLibrary { system, ..Self::with_font_dirs(Vec::new()) }
    }

    /// A library that looks for installed fonts in `dirs` (recursively) instead
    /// of the system's font directories.
    pub fn with_font_dirs(dirs: Vec<PathBuf>) -> Self {
        FontLibrary {
            system: Arc::new(Mutex::new(SystemFonts::new(dirs))),
            families: Vec::new(),
            family_ids: HashMap::new(),
            resolved: HashMap::new(),
            faces: HashMap::new(),
            web: HashMap::new(),
        }
    }

    fn id(&mut self, source: Source) -> FamilyId {
        if let Some(&id) = self.family_ids.get(&source) {
            return id;
        }
        self.families.push(source.clone());
        self.family_ids.insert(source, self.families.len() - 1);
        self.families.len() - 1
    }

    /// The source for one (normalised) CSS family name, if anything provides it.
    fn resolve(&mut self, name: &str) -> Option<Source> {
        if self.web.contains_key(name) {
            return Some(Source::Web(name.to_string()));
        }
        let mut system = lock(&self.system);
        system.scan();
        // Generic names are never font names; everything else is tried as one first.
        if !is_generic(name) && system.has_family(name) {
            return Some(Source::System(name.to_string()));
        }
        if let Some(alias) = aliases(name).iter().find(|alias| system.has_family(alias)) {
            return Some(Source::System(alias.to_string()));
        }
        if is_generic(name) {
            // No well-known font: any installed one will have to do.
            let pick = system.fallback_order.iter().find(|f| {
                system.families[*f].iter().any(|&id| system.faces[id].info.has_outlines)
            });
            return pick.map(|family| Source::System(family.clone()));
        }
        None
    }

    /// Whether a family of this name (case-insensitive) is installed or was
    /// registered as a web font. Aliases and generic names do not count.
    pub fn has_family(&mut self, name: &str) -> bool {
        let name = normalize(name);
        self.web.contains_key(&name) || (!is_generic(&name) && lock(&self.system).has_family(&name))
    }

    /// Pick the first available family from a CSS `font-family` list. Names
    /// match registered web fonts first, then installed families by their real
    /// names, then well-known substitutes (Arial → Liberation Sans, ...).
    pub fn family_for(&mut self, names: &[String]) -> FamilyId {
        let key = names.join(",");
        if let Some(&id) = self.resolved.get(&key) {
            return id;
        }
        let source = names
            .iter()
            .find_map(|name| self.resolve(&normalize(name)))
            // The browser default is a serif face.
            .or_else(|| self.resolve("serif"))
            .unwrap_or(Source::LastResort);
        let id = self.id(source);
        self.resolved.insert(key, id);
        id
    }

    pub fn key(&mut self, names: &[String], bold: bool, italic: bool) -> FontKey {
        FontKey { family: self.family_for(names), bold, italic }
    }

    /// Register a downloaded `@font-face` font (TrueType, OpenType, WOFF or
    /// WOFF2) under `family`. From then on the name resolves to it, ahead of
    /// any installed font of the same name; the nearest registered style is
    /// used, and characters it lacks still fall back to system fonts.
    pub fn add_web_font(&mut self, family: &str, bold: bool, italic: bool, data: Vec<u8>) -> Result<(), FontError> {
        let face = Arc::new(Face::new(Font::from_bytes(data)?));
        let name = normalize(family);
        let faces = self.web.entry(name.clone()).or_default();
        faces.retain(|f| (f.bold, f.italic) != (bold, italic));
        faces.push(WebFace { bold, italic, face });
        // Lists that skipped this name must be resolved again, and renderers
        // of this family may now have a closer style to use.
        self.resolved.clear();
        if let Some(&id) = self.family_ids.get(&Source::Web(name)) {
            self.faces.retain(|key, _| key.family != id);
        }
        Ok(())
    }

    /// Look up a registered `@font-face` web font matching any family in `families`.
    pub fn web_font(&self, families: &[String], bold: bool, italic: bool) -> Option<&Font> {
        if self.web.is_empty() {
            return None;
        }
        for raw in families {
            let name = normalize(raw);
            if let Some(faces) = self.web.get(&name) {
                if let Some(wf) = faces.iter().min_by_key(|f| usize::from(f.bold != bold) + usize::from(f.italic != italic)) {
                    return Some(&wf.face.font);
                }
            }
        }
        None
    }

    /// Drop all page-registered `@font-face` web fonts and their cached
    /// `TextRenderer` instances so same-site navigations in a reused renderer
    /// process do not accumulate fonts and shaped-run caches indefinitely.
    pub fn clear_web_fonts(&mut self) {
        if self.web.is_empty() {
            return;
        }
        let web_ids: std::collections::HashSet<FamilyId> = self
            .family_ids
            .iter()
            .filter_map(|(src, &id)| matches!(src, Source::Web(_)).then_some(id))
            .collect();
        self.web.clear();
        self.resolved.clear();
        if !web_ids.is_empty() {
            self.faces.retain(|key, _| !web_ids.contains(&key.family));
        }
    }

    /// Index system font directories and preload the core generic families
    /// (`sans-serif`, `serif`, `monospace`, `system-ui`) into memory before an
    /// OS sandbox locks down direct filesystem access.
    pub fn preload_for_sandbox(&mut self) {
        crate::preload_system_fonts();
        {
            let mut system = lock(&self.system);
            system.scan();
        }
        for generic in ["sans-serif", "serif", "monospace", "system-ui"] {
            let fam = self.family_for(&[generic.to_string()]);
            for (bold, italic) in [(false, false), (true, false), (false, true)] {
                let key = FontKey { family: fam, bold, italic };
                let _ = self.load(key);
            }
        }
        // Populate `cmap` coverage for faces already loaded in memory so
        // fallback lookups on them never need to re-open files on disk.
        let mut system = lock(&self.system);
        let ids: Vec<usize> = system
            .faces
            .iter()
            .enumerate()
            .filter(|(_, f)| f.loaded.as_ref().is_some_and(Option::is_some))
            .map(|(i, _)| i)
            .collect();
        for id in ids {
            let _ = system.covers(id, 'a');
        }
    }

    fn load(&mut self, key: FontKey) -> Option<Arc<Face>> {
        let source = self.families.get(key.family).cloned().unwrap_or(Source::LastResort);
        let face = match &source {
            Source::Web(name) => self.web.get(name).and_then(|faces| {
                let nearest = faces.iter().min_by_key(|f| (f.italic != key.italic, f.bold != key.bold))?;
                Some(at_weight(nearest.face.clone(), key.bold))
            }),
            Source::System(name) => lock(&self.system).load_family(name, key.bold, key.italic),
            Source::LastResort => None,
        };
        face.or_else(|| lock(&self.system).fallback('a', key.bold, key.italic, false))
            .or_else(|| {
                // Inside a locked-down sandbox, reuse any already-loaded face
                // rather than trying to re-open paths directly on disk.
                lock(&self.system).faces.iter().find_map(|f| f.loaded.as_ref().and_then(|o| o.clone()))
            })
            .or_else(|| {
                let kind = if key.bold { FontKind::Bold } else { FontKind::Regular };
                let font = load_system_font(kind).or_else(|| load_system_font(FontKind::Regular))?;
                Some(Arc::new(Face::new(font)))
            })
    }

    /// The renderer for a face, loading it the first time.
    ///
    /// # Panics
    /// If no usable font exists on the system at all.
    pub fn get(&mut self, key: FontKey) -> &mut TextRenderer {
        if !self.faces.contains_key(&key) {
            let face = self.load(key).expect("no usable font on this system");
            let fallback = Fallback {
                system: self.system.clone(),
                bold: key.bold,
                italic: key.italic,
                monospace: face.font.is_monospace(),
            };
            self.faces.insert(key, TextRenderer::with_fallback(face, fallback));
        }
        self.faces.get_mut(&key).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Canvas;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    /// A library, unless this machine has no fonts where we look for them.
    fn library() -> Option<FontLibrary> {
        let fonts = FontLibrary::new();
        let mut system = lock(&fonts.system);
        system.scan();
        let usable = !system.fallback_order.is_empty();
        drop(system);
        usable.then_some(fonts)
    }

    #[test]
    fn libraries_share_the_system_font_index() {
        // Indexed once per process, however many pages make a library.
        assert!(Arc::ptr_eq(&FontLibrary::new().system, &FontLibrary::new().system));
        let own = FontLibrary::with_font_dirs(Vec::new());
        assert!(!Arc::ptr_eq(&FontLibrary::new().system, &own.system));
    }

    fn family_of(fonts: &mut FontLibrary, list: &[&str], bold: bool, italic: bool) -> String {
        let key = fonts.key(&names(list), bold, italic);
        fonts.get(key).font().family_name().unwrap_or_default()
    }

    fn ink(canvas: &Canvas) -> usize {
        canvas.pixels.iter().filter(|&&p| p != 0xffffff).count()
    }

    #[test]
    fn families_resolve_by_real_name_and_alias() {
        let Some(mut fonts) = library() else { return };
        for installed in ["DejaVu Sans", "Liberation Serif", "Arial", "Segoe UI", "Noto Sans"] {
            if fonts.has_family(installed) {
                assert_eq!(family_of(&mut fonts, &["no such font", installed, "serif"], false, false), installed);
                // Names are case-insensitive and may be quoted.
                let quoted = format!("'{}'", installed.to_uppercase());
                assert_eq!(family_of(&mut fonts, &[&quoted], false, false), installed);
            }
        }
        if fonts.has_family("Liberation Sans") && !fonts.has_family("Arial") {
            assert_eq!(family_of(&mut fonts, &["Arial", "sans-serif"], false, false), "Liberation Sans");
            assert_eq!(family_of(&mut fonts, &["Helvetica"], false, false), "Liberation Sans");
            assert_eq!(family_of(&mut fonts, &["Times New Roman"], false, false), "Liberation Serif");
            assert_eq!(family_of(&mut fonts, &["Courier New"], false, false), "Liberation Mono");
        }
        assert!(!fonts.has_family("no such font"));
        assert!(!fonts.has_family("serif"));
        // The same list gives the same key; different styles differ only in style.
        let a = fonts.key(&names(&["serif"]), false, false);
        let b = fonts.key(&names(&["serif"]), true, false);
        assert_eq!(a.family, b.family);
        assert_ne!(a, b);
        // An unknown family alone falls back to the default serif.
        assert_eq!(fonts.key(&names(&["no such font"]), false, false), a);
    }

    #[test]
    fn generic_families_and_styles() {
        let Some(mut fonts) = library() else { return };
        for generic in ["serif", "sans-serif", "monospace", "cursive", "fantasy", "system-ui"] {
            let key = fonts.key(&names(&[generic]), false, false);
            assert!(fonts.get(key).measure("Hello", 16.0) > 10.0, "{generic}");
        }
        let mono = fonts.key(&names(&["monospace"]), false, false);
        let renderer = fonts.get(mono);
        if renderer.font().is_monospace() {
            assert_eq!(renderer.measure("iiii", 16.0), renderer.measure("MMMM", 16.0));
        }
        for family in ["Liberation Sans", "DejaVu Sans", "Arial"] {
            if !fonts.has_family(family) {
                continue;
            }
            let regular = fonts.key(&names(&[family]), false, false);
            let bold = fonts.key(&names(&[family]), true, false);
            let italic = fonts.key(&names(&[family]), false, true);
            assert_eq!(fonts.get(regular).font().weight(), 400, "{family}");
            assert_eq!(fonts.get(bold).font().weight(), 700, "{family}");
            assert!(!fonts.get(regular).font().is_italic(), "{family}");
            if family != "DejaVu Sans" || fonts.get(italic).font().is_italic() {
                assert!(fonts.get(italic).font().is_italic(), "{family}");
            }
            assert!(fonts.get(bold).measure("Hello", 16.0) > fonts.get(regular).measure("Hello", 16.0));
        }
    }

    #[test]
    fn measuring_matches_drawing_with_kerning_and_ligatures() {
        let Some(mut fonts) = library() else { return };
        for family in ["Liberation Sans", "Liberation Serif", "DejaVu Sans", "Arial", "serif"] {
            if family != "serif" && !fonts.has_family(family) {
                continue;
            }
            let key = fonts.key(&names(&[family]), false, false);
            let renderer = fonts.get(key);
            let mut canvas = Canvas::new(600, 60);
            canvas.clear(0xffffff);
            for text in ["AVATAR", "To Wave, office fi fl", "e\u{301}x\u{301} 中文 Ελληνικά Кириллица ∑ ☺"] {
                let measured = renderer.measure(text, 24.0);
                let drawn = renderer.draw(&mut canvas, text, 4.0, 40.0, 24.0, 0);
                assert!((measured - drawn).abs() < 0.01, "{family}: {text}");
                // Measuring again (now cached) gives the same answer.
                assert_eq!(renderer.measure(text, 24.0), measured);
            }
            assert!(ink(&canvas) > 200);
            if renderer.font().has_kerning() {
                let separate: f32 = "AV".chars().map(|c| renderer.advance(c, 24.0)).sum();
                assert!(renderer.measure("AV", 24.0) < separate - 0.2, "{family}");
            }
            // Clipping stops at whole glyphs and reports what was drawn.
            let full = renderer.measure("Hello", 24.0);
            let clipped = renderer.draw_clipped(&mut canvas, "Hello", 0.0, 40.0, 24.0, 0, full - 1.0);
            assert!(clipped < full && clipped > 0.0);
        }
    }

    #[test]
    fn missing_glyphs_fall_back_to_other_fonts() {
        let Some(mut fonts) = library() else { return };
        let key = fonts.key(&names(&["Liberation Serif", "serif"]), false, false);
        let mut covered = 0;
        for sample in ["中", "日本語", "한국어", "Ω", "Ж", "→", "∀", "☺", "العربية", "עברית", "ไทย", "हिन्दी"] {
            let first = sample.chars().next().unwrap();
            if fonts.get(key).font().has_glyph(first) {
                continue;
            }
            // Is there any font at all for it on this machine?
            if lock(&fonts.system).fallback(first, false, false, false).is_none() {
                continue;
            }
            covered += 1;
            let renderer = fonts.get(key);
            let mut canvas = Canvas::new(200, 60);
            canvas.clear(0xffffff);
            let measured = renderer.measure(sample, 24.0);
            let drawn = renderer.draw(&mut canvas, sample, 4.0, 40.0, 24.0, 0);
            assert!(measured > 4.0, "{sample}");
            assert!((measured - drawn).abs() < 0.01, "{sample}");
            assert!(ink(&canvas) > 20, "{sample} should leave ink");
            assert_eq!(renderer.advance(first, 24.0), renderer.measure(&first.to_string(), 24.0));
            // The fallback glyph is not the font's own missing-glyph box.
            let notdef = renderer.font().advance(0, 24.0);
            let widths: Vec<f32> = sample.chars().map(|c| renderer.advance(c, 24.0)).collect();
            assert!(widths.iter().any(|&w| (w - notdef).abs() > 0.01) || sample.chars().count() == 1, "{sample}");
        }
        // Emoji and unassigned characters must not crash, whatever is installed.
        let renderer = fonts.get(key);
        let mut canvas = Canvas::new(200, 60);
        let _ = renderer.draw(&mut canvas, "😀👍🏽\u{10FFFF}\u{E000}\u{200D}", 4.0, 40.0, 24.0, 0);
        eprintln!("fallback covered {covered} scripts");
    }

    fn web_fixture(name: &str) -> Option<Vec<u8>> {
        std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("../slop_font/tests/data").join(name)).ok()
    }

    #[test]
    fn web_fonts_take_priority() {
        let (Some(woff2), Some(woff)) = (web_fixture("subset.woff2"), web_fixture("subset.woff")) else { return };
        let Some(mut fonts) = library() else { return };
        let list = names(&["My Web Font", "monospace"]);
        let before = fonts.key(&list, false, false);
        assert!(!fonts.has_family("my web font"));
        assert!(fonts.add_web_font("My Web Font", false, false, b"not a font".to_vec()).is_err());
        assert_eq!(fonts.key(&list, false, false), before);

        fonts.add_web_font("My Web Font", false, false, woff2).unwrap();
        assert!(fonts.has_family("MY WEB FONT"));
        let after = fonts.key(&list, false, false);
        assert_ne!(after.family, before.family, "the cached resolution must be dropped");
        // The subset is 23 glyphs of DejaVu Sans.
        assert_eq!(fonts.get(after).font().num_glyphs(), 23);
        // Bold falls back to the only registered face until a bold one arrives.
        let bold = fonts.key(&list, true, false);
        assert_eq!(bold.family, after.family);
        assert_eq!(fonts.get(bold).font().num_glyphs(), 23);
        fonts.add_web_font("my web font", true, false, woff).unwrap();
        assert_eq!(fonts.key(&list, true, false), bold);

        // "B" is not in the subset: a system font supplies it.
        let renderer = fonts.get(after);
        assert!(!renderer.font().has_glyph('B'));
        let mut canvas = Canvas::new(100, 40);
        canvas.clear(0xffffff);
        let width = renderer.draw(&mut canvas, "AB", 2.0, 30.0, 24.0, 0);
        assert_eq!(width, renderer.measure("AB", 24.0));
        let notdef = renderer.font().advance(0, 24.0);
        assert!((renderer.advance('B', 24.0) - notdef).abs() > 0.01);

        // A web font may shadow an installed family.
        if fonts.has_family("DejaVu Sans Mono") {
            let list = names(&["DejaVu Sans Mono"]);
            let system = fonts.key(&list, false, false);
            fonts.add_web_font("DejaVu Sans Mono", false, false, web_fixture("subset.ttf").unwrap()).unwrap();
            let web = fonts.key(&list, false, false);
            assert_ne!(system.family, web.family);
            assert_eq!(fonts.get(web).font().num_glyphs(), 23);
        }
    }

    #[test]
    fn emoji_draw_in_colour_through_fallback() {
        let Some(mut fonts) = library() else { return };
        if !fonts.has_family("Noto Color Emoji") {
            return;
        }
        let key = fonts.key(&names(&["sans-serif"]), false, false);
        let renderer = fonts.get(key);
        let mut canvas = Canvas::new(80, 40);
        canvas.clear(0xffffff);
        let width = renderer.draw(&mut canvas, "a😀", 2.0, 30.0, 24.0, 0x000000);
        assert_eq!(width, renderer.measure("a😀", 24.0));
        let yellow = canvas.pixels.iter().filter(|&&p| (p >> 16) & 0xff > 200 && (p >> 8) & 0xff > 150 && p & 0xff < 100).count();
        assert!(yellow > 50, "{yellow} yellow pixels");
    }

    #[test]
    fn variable_fonts_take_the_weight_asked_for() {
        let Ok(data) = std::fs::read("/usr/share/fonts/truetype/ubuntu/Ubuntu[wdth,wght].ttf") else { return };
        let mut fonts = FontLibrary::with_font_dirs(Vec::new());
        // One @font-face for all weights.
        fonts.add_web_font("Var", false, false, data).unwrap();
        let regular = fonts.key(&names(&["var"]), false, false);
        let bold = fonts.key(&names(&["var"]), true, false);
        assert_eq!(fonts.get(regular).font().weight(), 400);
        assert_eq!(fonts.get(bold).font().weight(), 700);
        assert!(fonts.get(bold).measure("Hello", 16.0) > fonts.get(regular).measure("Hello", 16.0));

        // An installed variable font (Ubuntu-B.ttf is a link to it).
        let Some(mut fonts) = library() else { return };
        if fonts.has_family("Ubuntu") {
            let bold = fonts.key(&names(&["Ubuntu"]), true, false);
            assert_eq!(fonts.get(bold).font().weight(), 700);
        }
    }

    #[test]
    fn web_fonts_work_without_any_system_font_index() {
        let Some(data) = web_fixture("subset.ttf") else { return };
        let mut fonts = FontLibrary::with_font_dirs(Vec::new());
        fonts.add_web_font("Only", false, false, data).unwrap();
        let key = fonts.key(&names(&["only"]), false, true);
        let renderer = fonts.get(key);
        assert!(renderer.measure("AV", 20.0) > 0.0);
        // Nothing to fall back to: the missing-glyph box is used.
        assert_eq!(renderer.advance('B', 20.0), renderer.font().advance(0, 20.0));
    }

    #[test]
    fn scanning_is_fast_enough() {
        let start = std::time::Instant::now();
        let Some(mut fonts) = library() else { return };
        let _ = fonts.key(&names(&["sans-serif"]), false, false);
        let count = lock(&fonts.system).faces.len();
        eprintln!("indexed {count} faces in {:?}", start.elapsed());
        assert!(start.elapsed().as_secs() < 10);
    }

    #[test]
    fn space_after_fallback_emoji_uses_primary_font() {
        let Some(mut fonts) = library() else { return };
        let key = fonts.key(&names(&["sans-serif"]), false, false);
        let r = fonts.get(key);
        let full = r.measure("a 🤣 b", 20.0);
        let sum = r.measure("a", 20.0) + r.measure(" ", 20.0) + r.measure("🤣", 20.0) + r.measure(" ", 20.0) + r.measure("b", 20.0);
        assert!((full - sum).abs() < 1.0, "emoji space width drifted: full={full}, sum={sum}");
    }
}
