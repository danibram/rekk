//! Exports a transcribed recording to Markdown, SRT or WebVTT.
//!
//! Reads the `.json` sidecar owned by `whisper.rs` (never writes to it) and renders
//! one of three text formats next to the `.wav`. See `docs/plans/03-exports-md-srt-vtt.md`.

use std::{fs, path::Path};

use serde::{Deserialize, Serialize};

use crate::paths::RecordingPaths;
use crate::summarize::SummaryDoc;
use crate::whisper::{self, TranscriptDoc, TranscriptSegment, SPEAKER_ME, SPEAKER_THEM};

const ONE_HOUR_MS: u64 = 3_600_000;

#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ExportFormat {
    Markdown,
    Srt,
    Vtt,
}

impl ExportFormat {
    fn extension(self) -> &'static str {
        match self {
            ExportFormat::Markdown => "md",
            ExportFormat::Srt => "srt",
            ExportFormat::Vtt => "vtt",
        }
    }
}

#[derive(Serialize, Debug)]
pub struct ExportResult {
    pub file_path: String,
    pub content: String,
    /// True only for the Markdown-without-sidecar fallback (3.7 of the plan).
    pub degraded: bool,
}

/// Entry point used by the `export_transcript` Tauri command.
///
/// Sidecar present: all three formats render from it. Sidecar absent: Markdown
/// degrades to the plain `.txt` (no real timestamps); SRT/VTT are refused outright
/// rather than inventing timestamps from a line count.
pub fn export_transcript(audio_path: &Path, format: ExportFormat) -> Result<ExportResult, String> {
    let title = title_from_path(audio_path);

    // A sidecar with no segments is not a transcript: `stop_recording` writes one for
    // every recording to persist marks, so its mere existence proves nothing. Treat it
    // as absent, or SRT/VTT would happily emit an empty file and call it a success.
    let doc = whisper::transcript_doc(&audio_path.to_path_buf())
        .filter(|doc| !doc.segments.is_empty());

    match doc {
        Some(doc) => {
            let content = match format {
                ExportFormat::Markdown => render_markdown(&doc, &title),
                ExportFormat::Srt => render_srt(&doc.segments),
                ExportFormat::Vtt => render_vtt(&doc.segments),
            };
            write_export(audio_path, format, content, false)
        }
        None => match format {
            ExportFormat::Markdown => {
                let txt_path = RecordingPaths::for_audio(audio_path).sidecar("txt");
                let text = fs::read_to_string(&txt_path)
                    .map_err(|_| "No transcript available".to_string())?;
                let content = render_markdown_degraded(&title, &text);
                write_export(audio_path, format, content, true)
            }
            // No sidecar means no real timestamps for this recording, regardless of
            // whether a plain .txt exists — inventing times from a line count would
            // be worse than refusing, per the plan's 3.7.
            ExportFormat::Srt | ExportFormat::Vtt => Err(
                "Timestamps required for SRT/VTT export; this recording has no sidecar — re-transcribe it first"
                    .to_string(),
            ),
        },
    }
}

fn write_export(
    audio_path: &Path,
    format: ExportFormat,
    content: String,
    degraded: bool,
) -> Result<ExportResult, String> {
    let out_path = RecordingPaths::for_audio(audio_path).sidecar(format.extension());
    fs::write(&out_path, &content).map_err(|err| format!("Could not write export: {err}"))?;
    Ok(ExportResult {
        file_path: out_path.to_string_lossy().to_string(),
        content,
        degraded,
    })
}

fn title_from_path(audio_path: &Path) -> String {
    audio_path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| audio_path.to_string_lossy().to_string())
}

// ---------------------------------------------------------------------------
// Markdown
// ---------------------------------------------------------------------------

fn render_markdown(doc: &TranscriptDoc, title: &str) -> String {
    let mut out = String::new();

    out.push_str("---\n");
    out.push_str(&format!("title: {title}\n"));
    out.push_str(&format!("recorded_at: {}\n", doc.created_at));
    out.push_str(&format!("duration: {}\n", format_hhmmss(doc.duration_ms)));
    out.push_str(&format!("model: {}\n", doc.model));
    out.push_str(&format!("language: {}\n", doc.language));
    out.push_str(&format!("speakers: [{}]\n", speakers_yaml_list(&doc.segments)));
    out.push_str("tags: [rekk, transcript]\n");
    out.push_str("---\n\n");

    out.push_str(&format!("# {title}\n\n"));
    out.push_str(&format!(
        "**Duración:** {} · **Modelo:** {} · **Idioma:** {}\n\n",
        format_hhmmss(doc.duration_ms),
        doc.model,
        doc.language
    ));

    if let Some(section) = doc.summary.as_ref().and_then(render_summary_section) {
        out.push_str(&section);
    }

    let mark_lines: Vec<String> = doc
        .marks
        .iter()
        .filter_map(|m| mark_line(m, doc.duration_ms))
        .collect();
    if !mark_lines.is_empty() {
        out.push_str("## Marcas\n\n");
        for line in &mark_lines {
            out.push_str(line);
            out.push('\n');
        }
        out.push('\n');
    }

    out.push_str("## Transcripción\n\n");
    for seg in &doc.segments {
        let ts = format_ts(doc.duration_ms, seg.start);
        match seg.speaker.as_deref() {
            Some(speaker) => {
                out.push_str(&format!("**[{ts}]** **{speaker}:** {}\n\n", seg.text));
            }
            None => out.push_str(&format!("**[{ts}]** {}\n\n", seg.text)),
        }
    }

    out
}

/// Legacy fallback: no sidecar, so no metadata and no real timestamps — just the
/// `.txt` lines numbered as a pseudo-marker, same criterion the frontend already
/// uses for its own `.txt` fallback view.
fn render_markdown_degraded(title: &str, text: &str) -> String {
    let mut out = String::new();
    out.push_str("---\n");
    out.push_str(&format!("title: {title}\n"));
    out.push_str("tags: [rekk, transcript]\n");
    out.push_str("---\n\n");
    out.push_str(&format!("# {title}\n\n"));
    out.push_str("## Transcripción\n\n");
    for (i, line) in text.lines().filter(|l| !l.trim().is_empty()).enumerate() {
        out.push_str(&format!("**[{:02}]** {line}\n\n", i + 1));
    }
    out
}

/// `["me","them"]` style list, only for speakers actually present in the segments.
fn speakers_yaml_list(segments: &[TranscriptSegment]) -> String {
    let has_me = segments.iter().any(|s| s.speaker.as_deref() == Some(SPEAKER_ME));
    let has_them = segments.iter().any(|s| s.speaker.as_deref() == Some(SPEAKER_THEM));
    let mut list = Vec::new();
    if has_me {
        list.push(SPEAKER_ME);
    }
    if has_them {
        list.push(SPEAKER_THEM);
    }
    list.join(", ")
}

/// `summary` is owned by plan 06 (`summarize::SummaryDoc`) and typed since
/// then — this renders it directly instead of the multi-key guessing this
/// function used to do before that schema existed. `None` for a `null`
/// summary (never generated) or a value that does not deserialize at all
/// (`SummaryDoc`'s fields all default, so this only happens for genuinely
/// unrelated JSON, e.g. a hand-edited sidecar).
fn render_summary_section(value: &serde_json::Value) -> Option<String> {
    let summary: SummaryDoc = serde_json::from_value(value.clone()).ok()?;

    let mut out = String::new();
    out.push_str("## Resumen\n\n");
    if summary.stale {
        out.push_str(
            "> ⚠ desactualizado — esta grabación se ha vuelto a transcribir desde que se generó este resumen.\n\n",
        );
    }
    if !summary.narrative.trim().is_empty() {
        for line in summary.narrative.lines() {
            out.push_str("> ");
            out.push_str(line);
            out.push('\n');
        }
        out.push('\n');
    }
    if !summary.key_points.is_empty() {
        out.push_str("**Puntos clave:**\n\n");
        for point in &summary.key_points {
            out.push_str(&format!("- {point}\n"));
        }
        out.push('\n');
    }
    if !summary.action_items.is_empty() {
        out.push_str("**Acciones:**\n\n");
        for item in &summary.action_items {
            let owner = match item.owner.as_deref() {
                Some(SPEAKER_ME) => " (me)",
                Some(SPEAKER_THEM) => " (them)",
                _ => "",
            };
            out.push_str(&format!("- [ ] {}{owner}\n", item.text));
        }
        out.push('\n');
    }
    if summary.parse_fallback {
        out.push_str("*resumen sin estructurar — el modelo no devolvió el formato esperado.*\n\n");
    }
    // A summary that deserialized but carries nothing (e.g. every field still
    // at its default) is not worth a section header with nothing under it.
    if out.trim() == "## Resumen" {
        return None;
    }
    Some(out)
}

/// `marks` is opaque JSON owned by plan 07. A malformed entry (missing `at_ms`) is
/// skipped rather than failing the whole export.
fn mark_line(value: &serde_json::Value, total_duration_ms: u64) -> Option<String> {
    let at_ms = value.get("at_ms")?.as_f64()?;
    let label = value
        .get("label")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("");
    let ts = format_ts(total_duration_ms, at_ms / 1000.0);
    let line = format!("- `{ts}` — {label}");

    // A mark with a screenshot renders the image under its own line (plan 13
    // §3.7). Relative name, so Obsidian and GitHub resolve it as long as the
    // `.md` stays next to the recording — which is where the export writes it.
    // The blank line plus two-space indent is what keeps the image a block of
    // its own inside the list item instead of running on after the label.
    let Some(image) = value.get("image").and_then(|v| v.as_str()) else {
        return Some(line);
    };
    Some(format!("{line}\n\n  ![]({image})\n"))
}

/// Always `HH:MM:SS`, used for the header/front-matter duration where hours matter
/// regardless of how long the recording is.
fn format_hhmmss(duration_ms: u64) -> String {
    let total_secs = duration_ms / 1000;
    let h = total_secs / 3600;
    let m = (total_secs % 3600) / 60;
    let s = total_secs % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

/// Per-segment/per-mark timestamp: `mm:ss` unless the recording runs past an hour,
/// in which case every timestamp in the document switches to `H:MM:SS` — decided by
/// total duration, not per line, so the format stays consistent within one export.
fn format_ts(total_duration_ms: u64, secs: f64) -> String {
    let total_secs = secs.max(0.0).round() as u64;
    let h = total_secs / 3600;
    let m = (total_secs % 3600) / 60;
    let s = total_secs % 60;
    if total_duration_ms > ONE_HOUR_MS {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

// ---------------------------------------------------------------------------
// SRT / WebVTT
// ---------------------------------------------------------------------------

fn render_srt(segments: &[TranscriptSegment]) -> String {
    segments
        .iter()
        .enumerate()
        .map(|(i, seg)| {
            format!(
                "{}\n{} --> {}\n{}{}\n",
                i + 1,
                format_srt_timestamp(seg.start),
                format_srt_timestamp(seg.end),
                srt_speaker_prefix(seg.speaker.as_deref()),
                seg.text
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn render_vtt(segments: &[TranscriptSegment]) -> String {
    let body = segments
        .iter()
        .enumerate()
        .map(|(i, seg)| {
            let (open, close) = vtt_voice_tags(seg.speaker.as_deref());
            format!(
                "{}\n{} --> {}\n{open}{}{close}\n",
                i + 1,
                format_vtt_timestamp(seg.start),
                format_vtt_timestamp(seg.end),
                seg.text
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!("WEBVTT\n\n{body}")
}

/// SRT has no native concept of a speaker; the de-facto convention (Netflix and
/// subtitling tools) is a leading dash-bracket prefix on the first line of the cue.
fn srt_speaker_prefix(speaker: Option<&str>) -> String {
    match speaker {
        Some(SPEAKER_ME) => "- [me] ".to_string(),
        Some(SPEAKER_THEM) => "- [them] ".to_string(),
        _ => String::new(),
    }
}

/// WebVTT defines `<v [name]>` for exactly this purpose, unlike SRT.
fn vtt_voice_tags(speaker: Option<&str>) -> (&'static str, &'static str) {
    match speaker {
        Some(SPEAKER_ME) => ("<v Me>", "</v>"),
        Some(SPEAKER_THEM) => ("<v Them>", "</v>"),
        _ => ("", ""),
    }
}

fn format_timestamp(secs: f64, decimal_sep: char) -> String {
    let total_ms = (secs.max(0.0) * 1000.0).round() as u64;
    let ms = total_ms % 1000;
    let total_secs = total_ms / 1000;
    let s = total_secs % 60;
    let m = (total_secs / 60) % 60;
    let h = total_secs / 3600;
    format!("{h:02}:{m:02}:{s:02}{decimal_sep}{ms:03}")
}

fn format_srt_timestamp(secs: f64) -> String {
    format_timestamp(secs, ',')
}

fn format_vtt_timestamp(secs: f64) -> String {
    format_timestamp(secs, '.')
}

#[cfg(test)]
mod tests {
    use super::*;
    use whisper::ChannelsFlags;

    fn seg(start: f64, end: f64, text: &str, speaker: whisper::Speaker) -> TranscriptSegment {
        TranscriptSegment {
            path: "/tmp/x.wav".to_string(),
            index: 0,
            start,
            end,
            text: text.to_string(),
            speaker,
        }
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("rekk-export-test-{name}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn sample_doc() -> TranscriptDoc {
        TranscriptDoc {
            version: whisper::DOC_VERSION,
            audio: "rec.wav".to_string(),
            created_at: "2026-08-11T10:30:00+02:00".to_string(),
            duration_ms: 30_000,
            model: "small".to_string(),
            language: "es".to_string(),
            channels: ChannelsFlags { mic: true, system: true },
            segments: vec![
                seg(12.34, 15.02, "Buenos días", Some(SPEAKER_ME.to_string())),
                seg(15.5, 18.9, "Hola, dame un segundo", Some(SPEAKER_THEM.to_string())),
            ],
            marks: Vec::new(),
            summary: None,
            source: None,
            import: None,
            decode: None,
        }
    }

    // --- SRT vs VTT timestamp format ---

    #[test]
    fn srt_timestamp_uses_comma_for_milliseconds() {
        assert_eq!(format_srt_timestamp(12.34), "00:00:12,340");
    }

    #[test]
    fn vtt_timestamp_uses_dot_for_milliseconds() {
        assert_eq!(format_vtt_timestamp(12.34), "00:00:12.340");
    }

    #[test]
    fn timestamp_carries_over_hours_and_minutes_correctly() {
        // 1h 01m 01.5s
        assert_eq!(format_srt_timestamp(3661.5), "01:01:01,500");
    }

    // --- Markdown timestamp: mm:ss vs H:MM:SS, decided by total duration ---

    #[test]
    fn markdown_timestamp_is_mm_ss_under_one_hour() {
        assert_eq!(format_ts(30_000, 12.34), "00:12");
    }

    #[test]
    fn markdown_timestamp_switches_to_h_mm_ss_past_one_hour_total() {
        // Total duration over an hour switches every timestamp in the doc, even for
        // a segment early in the recording.
        assert_eq!(format_ts(3_601_000, 12.0), "0:00:12");
    }

    // --- Format generation ---

    #[test]
    fn render_srt_numbers_cues_sequentially_and_prefixes_speaker() {
        let doc = sample_doc();
        let srt = render_srt(&doc.segments);

        assert!(srt.starts_with("1\n00:00:12,340 --> 00:00:15,020\n- [me] Buenos días\n"));
        assert!(srt.contains("\n2\n00:00:15,500 --> 00:00:18,900\n- [them] Hola, dame un segundo\n"));
    }

    #[test]
    fn render_srt_omits_prefix_when_speaker_is_unknown() {
        let segments = vec![seg(0.0, 1.0, "sin hablante", None)];
        let srt = render_srt(&segments);
        assert!(srt.contains("\nsin hablante\n"));
        assert!(!srt.contains("[me]"));
        assert!(!srt.contains("[them]"));
    }

    #[test]
    fn render_vtt_starts_with_header_and_uses_voice_tags() {
        let doc = sample_doc();
        let vtt = render_vtt(&doc.segments);

        assert!(vtt.starts_with("WEBVTT\n\n1\n"));
        assert!(vtt.contains("<v Me>Buenos días</v>"));
        assert!(vtt.contains("<v Them>Hola, dame un segundo</v>"));
    }

    #[test]
    fn render_markdown_omits_summary_and_marks_sections_when_absent() {
        let doc = sample_doc();
        let md = render_markdown(&doc, "rec");

        assert!(!md.contains("## Resumen"));
        assert!(!md.contains("## Marcas"));
        assert!(md.contains("## Transcripción"));
        assert!(md.contains("**[00:12]** **me:** Buenos días"));
        assert!(md.contains("speakers: [me, them]"));
    }

    #[test]
    fn render_markdown_includes_summary_and_marks_when_present() {
        let mut doc = sample_doc();
        doc.summary = Some(serde_json::json!({ "narrative": "resumen de la reunión" }));
        doc.marks = vec![serde_json::json!({ "at_ms": 7_000, "label": "decisión" })];

        let md = render_markdown(&doc, "rec");

        assert!(md.contains("## Resumen\n\n> resumen de la reunión"));
        assert!(md.contains("## Marcas\n\n- `00:07` — decisión"));
    }

    /// Plan 13 §7.4 — a mark with a screenshot renders the image, one without
    /// renders exactly what it always did.
    #[test]
    fn render_markdown_embeds_the_image_of_marks_that_have_one() {
        let mut doc = sample_doc();
        doc.marks = vec![
            serde_json::json!({ "at_ms": 7_000, "label": "decisión" }),
            serde_json::json!({
                "at_ms": 20_000,
                "label": null,
                "image": "2026-08-13_09-45-12.shot-01.png"
            }),
        ];

        let md = render_markdown(&doc, "rec");

        assert!(md.contains("- `00:07` — decisión\n- `00:20` — \n\n  ![](2026-08-13_09-45-12.shot-01.png)"));
        // Relative name, never an absolute path: the reference has to survive
        // the recordings folder being moved.
        assert!(!md.contains("![](/"));
    }

    /// Plan 06's typed schema: `export.rs` reads `narrative`/`key_points`/
    /// `action_items` directly, no more multi-key guessing.
    #[test]
    fn render_markdown_renders_key_points_and_action_items_from_the_typed_summary() {
        let mut doc = sample_doc();
        doc.summary = Some(serde_json::json!({
            "narrative": "resumen de la reunión",
            "key_points": ["se decidió X", "se aprobó el presupuesto"],
            "action_items": [
                { "text": "enviar el informe", "owner": "me", "due": null },
                { "text": "revisar el contrato", "owner": "them", "due": null }
            ],
            "parse_fallback": false,
            "stale": false
        }));

        let md = render_markdown(&doc, "rec");

        assert!(md.contains("**Puntos clave:**\n\n- se decidió X\n- se aprobó el presupuesto"));
        assert!(md.contains("- [ ] enviar el informe (me)"));
        assert!(md.contains("- [ ] revisar el contrato (them)"));
    }

    #[test]
    fn render_markdown_flags_a_stale_summary_and_a_parse_fallback() {
        let mut doc = sample_doc();
        doc.summary = Some(serde_json::json!({
            "narrative": "texto sin estructura reconocible",
            "parse_fallback": true,
            "stale": true
        }));

        let md = render_markdown(&doc, "rec");

        assert!(md.contains("⚠ desactualizado"));
        assert!(md.contains("resumen sin estructurar"));
    }

    #[test]
    fn render_markdown_omits_the_summary_section_for_a_summary_with_nothing_in_it() {
        let mut doc = sample_doc();
        // Deserializes fine (every field defaults) but carries no actual content.
        doc.summary = Some(serde_json::json!({}));

        let md = render_markdown(&doc, "rec");
        assert!(!md.contains("## Resumen"));
    }

    #[test]
    fn render_markdown_speakers_list_is_empty_for_all_null_speakers() {
        let mut doc = sample_doc();
        doc.segments = vec![seg(0.0, 1.0, "mono", None)];

        let md = render_markdown(&doc, "rec");
        assert!(md.contains("speakers: []"));
        // No speaker prefix on a null-speaker line.
        assert!(md.contains("**[00:00]** mono"));
    }

    #[test]
    fn a_mark_missing_at_ms_is_skipped_rather_than_failing_export() {
        let mut doc = sample_doc();
        doc.marks = vec![serde_json::json!({ "label": "no timestamp" })];

        let md = render_markdown(&doc, "rec");
        assert!(!md.contains("## Marcas"));
    }

    // --- Degraded path: no sidecar ---

    #[test]
    fn markdown_degraded_omits_metadata_and_numbers_lines() {
        let md = render_markdown_degraded("legacy", "hola\nqué tal\n");
        assert!(!md.contains("duration:"));
        assert!(!md.contains("model:"));
        assert!(md.contains("**[01]** hola"));
        assert!(md.contains("**[02]** qué tal"));
    }

    #[test]
    fn export_degrades_markdown_when_txt_exists_but_no_sidecar() {
        let dir = temp_dir("degrade-md");
        let wav_path = dir.join("rec.wav");
        fs::write(dir.join("rec.txt"), "hola\nmundo\n").expect("seed txt");

        let result = export_transcript(&wav_path, ExportFormat::Markdown).expect("export");
        assert!(result.degraded);
        assert!(result.content.contains("**[01]** hola"));
        assert!(dir.join("rec.md").exists());
    }

    #[test]
    fn export_rejects_srt_without_sidecar_even_if_txt_exists() {
        let dir = temp_dir("reject-srt");
        let wav_path = dir.join("rec.wav");
        fs::write(dir.join("rec.txt"), "hola\n").expect("seed txt");

        let err = export_transcript(&wav_path, ExportFormat::Srt).expect_err("must reject");
        assert!(err.contains("Timestamps required"));
    }

    #[test]
    fn export_errors_when_nothing_was_ever_transcribed() {
        let dir = temp_dir("nothing");
        let wav_path = dir.join("rec.wav");

        let err = export_transcript(&wav_path, ExportFormat::Markdown).expect_err("must reject");
        assert_eq!(err, "No transcript available");
    }

    /// A recording that was stopped but never transcribed still gets a sidecar,
    /// because that is where marks are persisted. It carries no segments, so the
    /// timed formats must refuse rather than emit an empty, apparently-valid file.
    #[test]
    fn marks_only_sidecar_does_not_pass_as_a_transcript() {
        let dir = temp_dir("marks-only");
        let wav_path = dir.join("rec.wav");
        fs::write(&wav_path, b"").expect("wav placeholder");
        fs::write(
            dir.join("rec.json"),
            r#"{"version":1,"audio":"rec.wav","created_at":"","duration_ms":60000,
                "model":"","language":"","channels":{"mic":true,"system":true},
                "segments":[],"marks":[{"at_ms":4200,"label":null}],"summary":null}"#,
        )
        .expect("seed sidecar");

        for format in [ExportFormat::Srt, ExportFormat::Vtt] {
            let err = export_transcript(&wav_path, format).expect_err("must refuse");
            assert!(err.contains("Timestamps required"), "got: {err}");
        }
        // Markdown falls through to the .txt path, which does not exist either.
        assert!(export_transcript(&wav_path, ExportFormat::Markdown).is_err());
    }
}
