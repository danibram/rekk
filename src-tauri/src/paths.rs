//! Every path a recording owns (plan 12).
//!
//! A recording is never one file: audio (`.wav` or `.flac`), transcript (`.txt`),
//! sidecar (`.json`), exports (`.md`/`.srt`/`.vtt`) and the temporaries those
//! writes go through (`.flac.part`, `.json.tmp`). Before this module every one of
//! those was derived ad hoc with `Path::with_extension`, in seven files. That is
//! fine while there is a single on-disk shape and impossible to keep correct once
//! there are two, because a single missed call writes a file where nothing will
//! ever look for it.
//!
//! So all derivation lives here, and the two shapes differ by exactly one path
//! join:
//!
//! ```text
//! flat:    <root>/rek-20260813-094512.flac   + siblings next to it
//! folder:  <root>/2026-08-13_09-45-12/2026-08-13_09-45-12.flac + siblings next to it
//! ```
//!
//! The stem repeating inside the folder is deliberate (plan §3.3): every sibling
//! rule stays `"<stem>.<ext>" next to the audio`, and an exported `.md` dragged
//! into another app still says which meeting it came from.

use std::{
    fs,
    path::{Path, PathBuf},
};

use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};

use crate::encode::{FLAC_EXT, WAV_EXT};

/// On-disk shape of a single recording. Detected per recording, never a global
/// reinterpretation of what is already on disk (plan §3.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Layout {
    /// Audio and siblings directly in the recordings root, the only shape that
    /// existed before plan 12.
    Flat,
    /// Audio and siblings inside `<root>/<stem>/`.
    Folder,
}

/// Resolved location of one recording and everything derived from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordingPaths {
    /// Directory the audio and all its siblings live in. Equal to the
    /// recordings root when flat, to `<root>/<stem>` when folder.
    container: PathBuf,
    stem: String,
    layout: Layout,
}

impl RecordingPaths {
    /// Resolves the layout of an existing recording from its audio path alone.
    ///
    /// Purely lexical, with no filesystem access: a recording is in folder shape
    /// exactly when its audio sits in a directory named after its own stem. That
    /// keeps two recordings sharing a stem — `<root>/x.flac` and
    /// `<root>/x/x.flac` — resolving independently and correctly, which a
    /// "does `<root>/x/` exist?" probe could not do.
    pub fn for_audio(audio: &Path) -> Self {
        let stem = audio
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let container = audio
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        let layout = if container
            .file_name()
            .is_some_and(|name| name.to_string_lossy() == stem)
        {
            Layout::Folder
        } else {
            Layout::Flat
        };
        Self {
            container,
            stem,
            layout,
        }
    }

    /// Reserves a place for a recording that does not exist yet, creating the
    /// folder when the layout calls for one.
    ///
    /// `base` is the desired stem; a `-2`, `-3`… suffix is appended while the
    /// name is taken. Two recordings can only collide by starting in the same
    /// second, but the cost of not checking is silently overwriting the file
    /// that was already there.
    pub fn create_new(dir: &Path, base: &str, layout: Layout) -> Result<Self, String> {
        let mut stem = base.to_string();
        let mut n = 2;
        while is_taken(dir, &stem, layout) {
            stem = format!("{base}-{n}");
            n += 1;
        }
        let container = match layout {
            Layout::Flat => dir.to_path_buf(),
            Layout::Folder => dir.join(&stem),
        };
        if layout == Layout::Folder {
            fs::create_dir_all(&container)
                .map_err(|err| format!("Could not create recording folder: {err}"))?;
        }
        Ok(Self {
            container,
            stem,
            layout,
        })
    }

    pub fn audio_wav(&self) -> PathBuf {
        self.sidecar(WAV_EXT)
    }

    pub fn audio_flac(&self) -> PathBuf {
        self.sidecar(FLAC_EXT)
    }

    /// Any sibling of the recording, by extension: `txt`, `json`, `md`, `srt`,
    /// `vtt`, and the multi-part temporaries `json.tmp` and `flac.part`.
    pub fn sidecar(&self, ext: &str) -> PathBuf {
        self.container.join(format!("{}.{ext}", self.stem))
    }

    /// The directory holding the recording: its own folder, or the recordings
    /// root when flat.
    pub fn container(&self) -> &Path {
        &self.container
    }

    /// A screenshot taken during the recording (plan 13). Numbered rather than
    /// timestamped: the number is what keeps captures in the order they were
    /// taken when the container is sorted by name, and it needs no second clock
    /// agreeing with the recording's own.
    pub fn shot(&self, n: u32) -> PathBuf {
        self.sidecar(&format!("shot-{n:02}.png"))
    }

    /// Screenshots already on disk for this recording, in capture order.
    ///
    /// Read from the filesystem and not from the sidecar's `marks[]`: the
    /// sidecar is only written when the recording stops, so while one is
    /// running the files themselves are the only record of how many captures
    /// there have been. In the flat shape the stem prefix is what keeps this
    /// from picking up a neighbour's captures out of the shared root.
    pub fn shots(&self) -> Vec<PathBuf> {
        let mut found = self.shot_entries();
        found.sort_by_key(|(n, _)| *n);
        found.into_iter().map(|(_, path)| path).collect()
    }

    /// Number for the next screenshot: one past the highest already on disk, so
    /// a capture whose mark never made it into a sidecar still cannot be
    /// overwritten by the next one.
    pub fn next_shot_index(&self) -> u32 {
        self.shot_entries()
            .iter()
            .map(|(n, _)| *n)
            .max()
            .unwrap_or(0)
            + 1
    }

    fn shot_entries(&self) -> Vec<(u32, PathBuf)> {
        let prefix = format!("{}.shot-", self.stem);
        let Ok(entries) = fs::read_dir(&self.container) else {
            return Vec::new();
        };
        entries
            .filter_map(|entry| {
                let path = entry.ok()?.path();
                let name = path.file_name()?.to_str()?;
                let n = name
                    .strip_prefix(&prefix)?
                    .strip_suffix(".png")?
                    .parse()
                    .ok()?;
                Some((n, path))
            })
            .collect()
    }

    pub fn is_folder(&self) -> bool {
        self.layout == Layout::Folder
    }

    /// Gives back a folder `create_new` reserved for a recording that then
    /// never happened. Non-recursive, so it is a no-op the moment anything at
    /// all was written into it — and always a no-op in the flat shape, where
    /// the container is the shared recordings root.
    pub fn discard_if_unused(&self) {
        if self.layout == Layout::Folder {
            let _ = fs::remove_dir(&self.container);
        }
    }

    /// Identity of the recording, independent of which container it is stored
    /// in. Two files that differ only in extension share it; a flat `x.flac`
    /// and a folder `x/x.flac` do not.
    pub fn key(&self) -> PathBuf {
        self.container.join(&self.stem)
    }
}

fn is_taken(dir: &Path, stem: &str, layout: Layout) -> bool {
    match layout {
        // The `.flac` counts as taken too: a `.wav` is only ever a staging file
        // that a `.flac` of the same stem replaces.
        Layout::Flat => {
            dir.join(format!("{stem}.{WAV_EXT}")).exists()
                || dir.join(format!("{stem}.{FLAC_EXT}")).exists()
        }
        Layout::Folder => dir.join(stem).exists(),
    }
}

/// Stem for a new recording.
///
/// The folder shape gets `2026-08-13_09-45-12`: it still sorts chronologically
/// by name, which is the requirement, but separates date from time so it can be
/// read at a glance. No `:` (the Finder swaps `:` and `/` and shows a broken
/// name) and no spaces (which complicate every use from a terminal).
///
/// The flat shape keeps the pre-plan-12 `rek-20260813-094512` untouched, so
/// nothing about existing installs changes until the user opts in.
pub fn recording_stem(layout: Layout, now: DateTime<Local>) -> String {
    match layout {
        Layout::Flat => format!("rek-{}", now.format("%Y%m%d-%H%M%S")),
        Layout::Folder => now.format("%Y-%m-%d_%H-%M-%S").to_string(),
    }
}

/// Stem for a new import. Keeps plan 08's distinct `rekk-import-` prefix in both
/// shapes so an import is recognizable before reading its sidecar; imports
/// therefore sort as their own chronological group rather than interleaved with
/// recordings.
pub fn import_stem(layout: Layout, now: DateTime<Local>) -> String {
    match layout {
        Layout::Flat => format!("rekk-import-{}", now.format("%Y%m%d-%H%M%S")),
        Layout::Folder => format!("rekk-import-{}", now.format("%Y-%m-%d_%H-%M-%S")),
    }
}

/// Audio files inside `dir`, if `dir` is a recording folder.
///
/// Both containers are returned when both exist: an interrupted conversion
/// leaves a `.wav` beside its `.flac`, and `dedupe_converted` needs to see the
/// pair to collapse it. Anything else — a directory the user made themselves, a
/// folder whose audio is named differently — yields nothing and is ignored in
/// silence (plan §3.6).
pub fn folder_audio(dir: &Path) -> Vec<PathBuf> {
    let Some(stem) = dir.file_name().map(|n| n.to_string_lossy().to_string()) else {
        return Vec::new();
    };
    [FLAC_EXT, WAV_EXT]
        .iter()
        .map(|ext| dir.join(format!("{stem}.{ext}")))
        .filter(|p| p.is_file())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> DateTime<Local> {
        Local.with_ymd_and_hms(y, mo, d, h, mi, s).single().expect("valid local time")
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rekk-paths-test-{name}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    /// §7.1 — the folder name has to sort chronologically as plain text, which
    /// is the whole reason it is shaped the way it is.
    #[test]
    fn folder_names_sort_chronologically_as_text() {
        let mut names = vec![
            recording_stem(Layout::Folder, at(2026, 8, 13, 9, 45, 12)),
            recording_stem(Layout::Folder, at(2025, 12, 31, 23, 59, 59)),
            recording_stem(Layout::Folder, at(2026, 8, 13, 9, 5, 12)),
            recording_stem(Layout::Folder, at(2026, 1, 2, 3, 4, 5)),
            recording_stem(Layout::Folder, at(2026, 8, 3, 9, 45, 12)),
        ];
        let mut chronological = names.clone();
        chronological.reverse();
        names.sort();

        assert_eq!(
            names,
            vec![
                "2025-12-31_23-59-59",
                "2026-01-02_03-04-05",
                "2026-08-03_09-45-12",
                "2026-08-13_09-05-12",
                "2026-08-13_09-45-12",
            ]
        );
        // Zero padding everywhere is what makes that true; without it "9-5-12"
        // would sort after "10-...".
        assert!(chronological.iter().all(|n| n.len() == "2026-08-13_09-45-12".len()));
        assert!(!names.iter().any(|n| n.contains(':') || n.contains(' ')));
    }

    /// §7.2 — including the case the detection has to get right: the same stem
    /// present both flat and as a folder.
    #[test]
    fn for_audio_detects_both_shapes_even_for_a_shared_stem() {
        let root = Path::new("/Music/Rek");

        let flat = RecordingPaths::for_audio(&root.join("x.flac"));
        assert!(!flat.is_folder());
        assert_eq!(flat.container(), root);
        assert_eq!(flat.sidecar("txt"), root.join("x.txt"));

        let folder = RecordingPaths::for_audio(&root.join("x").join("x.flac"));
        assert!(folder.is_folder());
        assert_eq!(folder.container(), root.join("x"));
        assert_eq!(folder.sidecar("txt"), root.join("x").join("x.txt"));

        // Same stem, different recordings: nothing derived may collide.
        assert_ne!(flat.key(), folder.key());
        assert_ne!(flat.sidecar("json"), folder.sidecar("json"));

        // A folder whose audio is named differently is not a recording folder.
        let odd = RecordingPaths::for_audio(&root.join("x").join("other.flac"));
        assert!(!odd.is_folder());
    }

    /// §7.3 — the refactor must not move a single byte in the flat shape.
    ///
    /// Spelled out as literals rather than compared against `Path::with_extension`
    /// on purpose: these are the names that are actually on users' disks today,
    /// and restating the old implementation would pass even if that
    /// implementation had been the wrong thing all along.
    #[test]
    fn flat_siblings_match_the_pre_plan_12_derivation() {
        let root = Path::new("/Music/Rek");
        let audio = root.join("rek-20260813-094512.wav");
        let paths = RecordingPaths::for_audio(&audio);

        assert_eq!(paths.container(), root);
        assert_eq!(paths.audio_wav(), root.join("rek-20260813-094512.wav"));
        assert_eq!(paths.audio_flac(), root.join("rek-20260813-094512.flac"));
        for (ext, expected) in [
            ("txt", "rek-20260813-094512.txt"),
            ("json", "rek-20260813-094512.json"),
            ("md", "rek-20260813-094512.md"),
            ("srt", "rek-20260813-094512.srt"),
            ("vtt", "rek-20260813-094512.vtt"),
            ("json.tmp", "rek-20260813-094512.json.tmp"),
            ("flac.part", "rek-20260813-094512.flac.part"),
        ] {
            assert_eq!(paths.sidecar(ext), root.join(expected), "sibling .{ext} moved");
        }

        // And the same holds starting from the `.flac`, which is what every
        // caller actually holds once the conversion has run.
        let from_flac = RecordingPaths::for_audio(&root.join("rek-20260813-094512.flac"));
        assert_eq!(from_flac, paths);

        // Legacy import name, same rules.
        let legacy = root.join("rekk-import-20260101-120000.flac");
        assert_eq!(
            RecordingPaths::for_audio(&legacy).sidecar("json"),
            root.join("rekk-import-20260101-120000.json")
        );
    }

    #[test]
    fn create_new_places_the_audio_and_its_siblings_where_the_layout_says() {
        let root = temp_dir("create-new");

        let flat = RecordingPaths::create_new(&root, "rek-20260813-094512", Layout::Flat)
            .expect("flat");
        assert_eq!(flat.audio_wav(), root.join("rek-20260813-094512.wav"));
        assert_eq!(flat.container(), root);

        let folder = RecordingPaths::create_new(&root, "2026-08-13_09-45-12", Layout::Folder)
            .expect("folder");
        assert!(folder.container().is_dir(), "the folder must exist already");
        assert_eq!(
            folder.audio_wav(),
            root.join("2026-08-13_09-45-12").join("2026-08-13_09-45-12.wav")
        );
        // Round trip: what `create_new` builds is what `for_audio` reads back.
        assert_eq!(RecordingPaths::for_audio(&folder.audio_flac()), folder);
        assert_eq!(RecordingPaths::for_audio(&flat.audio_flac()), flat);
    }

    #[test]
    fn create_new_never_lands_on_a_name_already_in_use() {
        let root = temp_dir("collision");
        fs::write(root.join("rek-x.flac"), b"taken").expect("write");
        fs::create_dir_all(root.join("2026-08-13_09-45-12")).expect("dir");

        let flat = RecordingPaths::create_new(&root, "rek-x", Layout::Flat).expect("flat");
        assert_eq!(flat.audio_wav(), root.join("rek-x-2.wav"));

        let folder =
            RecordingPaths::create_new(&root, "2026-08-13_09-45-12", Layout::Folder).expect("folder");
        assert_eq!(folder.container(), root.join("2026-08-13_09-45-12-2"));
    }

    #[test]
    fn folder_audio_finds_a_recording_and_ignores_anything_else() {
        let root = temp_dir("folder-audio");

        let rec = root.join("2026-08-13_09-45-12");
        fs::create_dir_all(&rec).expect("dir");
        fs::write(rec.join("2026-08-13_09-45-12.flac"), b"a").expect("write");
        fs::write(rec.join("2026-08-13_09-45-12.txt"), b"a").expect("write");
        assert_eq!(folder_audio(&rec), vec![rec.join("2026-08-13_09-45-12.flac")]);

        // Interrupted conversion: both containers, so the de-duplication can see
        // the pair.
        fs::write(rec.join("2026-08-13_09-45-12.wav"), b"a").expect("write");
        assert_eq!(folder_audio(&rec).len(), 2);

        // Somebody's own folder, with audio in it that is simply not ours.
        let mine = root.join("interviews");
        fs::create_dir_all(&mine).expect("dir");
        fs::write(mine.join("take1.flac"), b"a").expect("write");
        assert!(folder_audio(&mine).is_empty());

        // A folder with the right name but nothing in it.
        let empty = root.join("2026-01-01_00-00-00");
        fs::create_dir_all(&empty).expect("dir");
        assert!(folder_audio(&empty).is_empty());
    }

    #[test]
    fn import_stems_stay_distinguishable_in_both_shapes() {
        let now = at(2026, 8, 13, 9, 45, 12);
        assert_eq!(import_stem(Layout::Flat, now), "rekk-import-20260813-094512");
        assert_eq!(
            import_stem(Layout::Folder, now),
            "rekk-import-2026-08-13_09-45-12"
        );
        assert_eq!(recording_stem(Layout::Flat, now), "rek-20260813-094512");
    }
}
