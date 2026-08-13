//! Screenshots pinned to the recording's timeline (plan 13).
//!
//! A screenshot is a mark with an image attached: the instant, the anchoring to
//! a transcript segment and the Markdown section all already exist (plan 07 and
//! plan 03), so the only new problems are the two this module exists for —
//! reading the clock at the right moment, and telling a cancelled capture from a
//! successful one.
//!
//! The launcher is a trait rather than a direct `Command` call so both of those
//! can be tested without invoking `/usr/sbin/screencapture` and without taking a
//! picture of whatever happens to be on the screen of the machine running the
//! tests.

use std::{path::Path, process::Command};

use serde::{Deserialize, Serialize};

use crate::{paths::RecordingPaths, Mark};

const SCREENCAPTURE_BIN: &str = "/usr/sbin/screencapture";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureMode {
    /// The native crosshair the user already knows. Default.
    Selection,
    /// The whole screen, with no interaction at all. The mode to use *while
    /// sharing the screen* (plan §3.2): the selection crosshair is visible to
    /// everyone else in the call, this is not.
    FullScreen,
}

/// Runs one capture. The real implementation shells out; tests substitute their
/// own to exercise the timing and cancellation rules.
pub trait ShotLauncher {
    /// `Ok(())` means the tool ran, **not** that it produced anything: a
    /// cancelled selection is a successful run that writes no file, and telling
    /// those apart is `capture`'s job, not the launcher's.
    fn launch(&self, mode: CaptureMode, dest: &Path) -> Result<(), String>;
}

pub struct ScreenCaptureCli;

impl ShotLauncher for ScreenCaptureCli {
    fn launch(&self, mode: CaptureMode, dest: &Path) -> Result<(), String> {
        let mut cmd = Command::new(SCREENCAPTURE_BIN);
        // `-x` in both modes: the shutter sound would go out over the meeting
        // *and* be recorded through the system audio channel.
        cmd.arg("-x");
        if mode == CaptureMode::Selection {
            cmd.arg("-i");
        }
        let status = cmd
            .arg(dest)
            .status()
            .map_err(|err| format!("Could not run screencapture: {err}"))?;
        if !status.success() {
            return Err(format!("screencapture failed: {status}"));
        }
        Ok(())
    }
}

/// Captures one screenshot for a recording and returns the mark it produced.
///
/// `Ok(None)` is a cancelled capture, which is a normal outcome and not an
/// error. `clock` yields the mark timestamp in the recording's own timeline.
pub fn capture(
    paths: &RecordingPaths,
    mode: CaptureMode,
    clock: &dyn Fn() -> u64,
    launcher: &dyn ShotLauncher,
) -> Result<Option<Mark>, String> {
    // Before the subprocess, never after (plan §3.1). `screencapture -i` blocks
    // for as long as the user takes to drag the selection, so a timestamp read
    // on the way out would anchor the image several seconds past whatever it was
    // that prompted the capture — silently, and always in the same direction.
    let at_ms = clock();

    let dest = paths.shot(paths.next_shot_index());
    launcher.launch(mode, &dest)?;

    if !dest.is_file() {
        // Esc: `screencapture` exits 0 having written nothing. A mark pointing
        // at an image that does not exist is worse than not having captured at
        // all (plan §3.3), so this leaves no trace whatsoever.
        return Ok(None);
    }

    // Relative name, not an absolute path (plan §3.5): moving or renaming the
    // recordings folder must not break the reference, and the exported Markdown
    // resolves the image by sitting next to it.
    let image = dest
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();

    Ok(Some(Mark {
        at_ms,
        label: None,
        image: Some(image),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rekk-shot-test-{name}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    /// Stands in for `screencapture`: writes the file (or not, when the user
    /// cancels) and, crucially, takes time doing it — the clock it is handed
    /// moves forward exactly as the real one does while a selection is dragged.
    struct FakeLauncher<'a> {
        writes: bool,
        clock: &'a AtomicU64,
        takes_ms: u64,
    }

    impl ShotLauncher for FakeLauncher<'_> {
        fn launch(&self, _mode: CaptureMode, dest: &Path) -> Result<(), String> {
            self.clock.fetch_add(self.takes_ms, Ordering::Relaxed);
            if self.writes {
                fs::write(dest, b"\x89PNG").map_err(|err| err.to_string())?;
            }
            Ok(())
        }
    }

    /// §7.1 — the `at_ms` comes from the moment the capture was asked for, not
    /// from the moment the user finished dragging the selection eight seconds
    /// later. Nothing about the result distinguishes the two cases after the
    /// fact, which is why this is a test and not a code review note.
    #[test]
    fn timestamp_is_taken_before_the_subprocess_runs() {
        let root = temp_dir("instant");
        let paths = RecordingPaths::create_new(&root, "2026-08-13_09-45-12", crate::paths::Layout::Folder)
            .expect("paths");

        let clock = AtomicU64::new(30_000);
        let mark = capture(
            &paths,
            CaptureMode::Selection,
            &|| clock.load(Ordering::Relaxed),
            &FakeLauncher { writes: true, clock: &clock, takes_ms: 8_000 },
        )
        .expect("capture")
        .expect("a file was written, so there is a mark");

        assert_eq!(mark.at_ms, 30_000, "the mark was anchored to the end of the drag");
        assert_eq!(clock.load(Ordering::Relaxed), 38_000, "the fake launcher must actually take time");
    }

    /// §7.2 — Esc leaves no mark, no file and no error.
    #[test]
    fn a_cancelled_capture_leaves_nothing_behind() {
        let root = temp_dir("cancel");
        let paths = RecordingPaths::create_new(&root, "2026-08-13_09-45-12", crate::paths::Layout::Folder)
            .expect("paths");

        let clock = AtomicU64::new(1_000);
        let result = capture(
            &paths,
            CaptureMode::Selection,
            &|| clock.load(Ordering::Relaxed),
            &FakeLauncher { writes: false, clock: &clock, takes_ms: 2_000 },
        )
        .expect("cancelling is not an error");

        assert!(result.is_none(), "a cancelled capture must not produce a mark");
        assert!(paths.shots().is_empty(), "no file may be left behind");
        assert_eq!(
            paths.next_shot_index(),
            1,
            "and the numbering must not have advanced"
        );
    }

    /// §7.3 — numbering starts past whatever is already on disk, including a
    /// capture from earlier in this same recording and one whose mark was never
    /// persisted (the app was killed before `stop_recording` ran).
    #[test]
    fn numbering_never_collides_with_existing_captures() {
        let root = temp_dir("numbering");
        let paths = RecordingPaths::create_new(&root, "2026-08-13_09-45-12", crate::paths::Layout::Folder)
            .expect("paths");
        let clock = AtomicU64::new(0);

        let first = capture(
            &paths,
            CaptureMode::FullScreen,
            &|| clock.load(Ordering::Relaxed),
            &FakeLauncher { writes: true, clock: &clock, takes_ms: 0 },
        )
        .expect("capture")
        .expect("mark");
        assert_eq!(first.image.as_deref(), Some("2026-08-13_09-45-12.shot-01.png"));

        let second = capture(
            &paths,
            CaptureMode::FullScreen,
            &|| clock.load(Ordering::Relaxed),
            &FakeLauncher { writes: true, clock: &clock, takes_ms: 0 },
        )
        .expect("capture")
        .expect("mark");
        assert_eq!(second.image.as_deref(), Some("2026-08-13_09-45-12.shot-02.png"));

        // A stray capture from a run that never got its sidecar written.
        fs::write(paths.shot(7), b"x").expect("write");
        let third = capture(
            &paths,
            CaptureMode::FullScreen,
            &|| clock.load(Ordering::Relaxed),
            &FakeLauncher { writes: true, clock: &clock, takes_ms: 0 },
        )
        .expect("capture")
        .expect("mark");
        assert_eq!(third.image.as_deref(), Some("2026-08-13_09-45-12.shot-08.png"));
        assert_eq!(paths.shots().len(), 4);

        // Flat layout: the stem prefix is what keeps two recordings sharing a
        // root from numbering over each other.
        let flat = RecordingPaths::for_audio(&root.join("rek-20260813-094512.wav"));
        assert_eq!(flat.next_shot_index(), 1);
        assert_eq!(flat.shot(1), root.join("rek-20260813-094512.shot-01.png"));
    }

    /// A launcher that fails is still a failure — only "ran fine, wrote nothing"
    /// means cancelled.
    #[test]
    fn a_failing_launcher_is_an_error_not_a_cancellation() {
        let root = temp_dir("launch-error");
        let paths = RecordingPaths::for_audio(&root.join("rek-x.wav"));

        struct Broken;
        impl ShotLauncher for Broken {
            fn launch(&self, _mode: CaptureMode, _dest: &Path) -> Result<(), String> {
                Err("no such binary".to_string())
            }
        }

        assert!(capture(&paths, CaptureMode::Selection, &|| 0, &Broken).is_err());
    }
}
