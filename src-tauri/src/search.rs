//! Full-text search across the recordings library (plan 17).
//!
//! No index, on purpose (plan 17 §3.3): keeping one correct would mean invalidating
//! it on delete, re-transcribe, `delete_transcript`, import, FLAC conversion **and**
//! the user editing a `.txt` by hand in a folder they have full access to. A stale
//! index does not return worse results, it returns *false* ones, which is the
//! fastest way to lose trust in a search box. The cost of reading instead is
//! measured in §7.4 of the plan, and that number is what would justify an index.
//!
//! Deliberately not gated behind `#[cfg(target_os = "macos")]`, and deliberately
//! reading the sidecar as raw `serde_json::Value` rather than
//! `whisper::TranscriptDoc` — the same choice `webhook.rs` and `summarize.rs`
//! document. It only ever reads files some other (mac-only) part of the app wrote.

use std::{fs, path::Path};

use serde::Serialize;

use crate::paths::RecordingPaths;

/// Fragments collected per recording before it stops being read. Three is enough
/// to show why a recording matched; a count nobody displays is not worth the I/O.
const MAX_SNIPPETS: usize = 3;

/// Characters kept either side of the match. The drawer is 472 px wide, so a whole
/// segment would not fit on the row anyway.
const SNIPPET_PAD: usize = 60;

#[derive(Serialize, PartialEq, Debug)]
pub struct Snippet {
    /// Where in the recording this text was said, when the sidecar could tell us.
    /// `None` for a legacy `.txt`, for a filename match and for the summary — none
    /// of which carry timestamps.
    pub at_ms: Option<u64>,
    pub text: String,
}

#[derive(Serialize, PartialEq, Debug)]
pub struct SearchHit {
    pub path: String,
    pub name: String,
    pub modified_secs: i64,
    pub duration_ms: u64,
    pub snippets: Vec<Snippet>,
    /// `"name" | "text" | "marks" | "summary"`, in that order, so the UI can say
    /// why a recording with no snippet still matched.
    pub matched_in: Vec<String>,
}

// --- Matching -----------------------------------------------------------------

/// Lowercases and folds accented vowels.
///
/// Folding accents is not a nicety in Spanish, it is the normal case: searching
/// "grabacion" has to find "grabación". **`ñ` is deliberately left alone** —
/// folding it would make "año" match "ano", and that ridicule costs more than the
/// convenience buys.
pub fn normalize(s: &str) -> String {
    s.chars()
        .flat_map(|c| c.to_lowercase())
        .map(|c| match c {
            'á' | 'à' | 'ä' | 'â' | 'ã' => 'a',
            'é' | 'è' | 'ë' | 'ê' => 'e',
            'í' | 'ì' | 'ï' | 'î' => 'i',
            'ó' | 'ò' | 'ö' | 'ô' | 'õ' => 'o',
            'ú' | 'ù' | 'ü' | 'û' => 'u',
            other => other,
        })
        .collect()
}

/// Splits a query into normalized terms. Whitespace only, no quoted phrases in v1.
pub fn terms_of(query: &str) -> Vec<String> {
    normalize(query)
        .split_whitespace()
        .map(|t| t.to_string())
        .collect()
}

/// Every term must appear, in any order (AND).
///
/// OR would make a two-word query return more rows than a one-word one, which
/// reads as the search being broken rather than generous.
pub fn matches(haystack: &str, terms: &[String]) -> bool {
    if terms.is_empty() {
        return false;
    }
    let normalized = normalize(haystack);
    terms.iter().all(|term| normalized.contains(term.as_str()))
}

/// Byte offset, within the **normalized** form of `text`, of the first term that
/// occurs in it.
fn first_hit(normalized: &str, terms: &[String]) -> Option<usize> {
    terms
        .iter()
        .filter_map(|term| normalized.find(term.as_str()))
        .min()
}

/// A short excerpt of `text` around the first matching term, cut on whitespace so
/// words are not sliced in half.
pub fn snippet_around(text: &str, terms: &[String]) -> String {
    let chars: Vec<char> = text.chars().collect();
    let normalized = normalize(text);
    let byte_hit = first_hit(&normalized, terms).unwrap_or(0);
    // Char offset into the *normalized* string, used to index the original one.
    // `to_lowercase` is one-to-many for a handful of characters (`İ` becomes two),
    // so the two are not guaranteed to line up — the clamp is what keeps a
    // pathological input from slicing out of bounds below rather than an assumption
    // that they always agree.
    let hit = normalized[..byte_hit].chars().count().min(chars.len());

    let start = hit.saturating_sub(SNIPPET_PAD);
    let end = (hit + SNIPPET_PAD).min(chars.len());

    // Pull the window back to word boundaries when we cut mid-word.
    let start = if start == 0 {
        0
    } else {
        chars[start..end]
            .iter()
            .position(|c| c.is_whitespace())
            .map(|offset| start + offset + 1)
            .unwrap_or(start)
    };
    let end = if end == chars.len() {
        end
    } else {
        chars[start..end]
            .iter()
            .rposition(|c| c.is_whitespace())
            .map(|offset| start + offset)
            .unwrap_or(end)
    };

    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.extend(chars[start..end.max(start)].iter());
    if end < chars.len() {
        out.push('…');
    }
    out.trim().to_string()
}

// --- Collecting ---------------------------------------------------------------

/// Searches one recording, returning `None` when nothing in it matched.
fn search_one(audio: &Path, terms: &[String]) -> Option<SearchHit> {
    let siblings = RecordingPaths::for_audio(audio);
    let meta = fs::metadata(audio).ok()?;
    let name = audio.file_name()?.to_str()?.to_string();

    let sidecar: Option<serde_json::Value> = fs::read_to_string(siblings.sidecar("json"))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok());

    let mut snippets: Vec<Snippet> = Vec::new();
    let mut matched_in: Vec<String> = Vec::new();

    // 1. The name, including an import's original file name — which is what the
    //    drawer actually shows for those rows (`RecordingEntry::original_name`).
    let original_name = sidecar
        .as_ref()
        .and_then(|doc| doc.get("import"))
        .and_then(|import| import.get("original_name"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    if matches(&name, terms)
        || original_name
            .as_deref()
            .is_some_and(|original| matches(original, terms))
    {
        matched_in.push("name".to_string());
    }

    // 2. The transcript. The sidecar wins over the `.txt` when both exist: its
    //    segments carry timestamps, which is what lets the UI jump to the moment.
    let segments = sidecar
        .as_ref()
        .and_then(|doc| doc.get("segments"))
        .and_then(|v| v.as_array());
    match segments {
        Some(segments) if !segments.is_empty() => {
            for segment in segments {
                if snippets.len() >= MAX_SNIPPETS {
                    break;
                }
                let Some(text) = segment.get("text").and_then(|v| v.as_str()) else {
                    continue;
                };
                if !matches(text, terms) {
                    continue;
                }
                let at_ms = segment
                    .get("start")
                    .and_then(|v| v.as_f64())
                    .map(|start| (start * 1000.0).round().max(0.0) as u64);
                snippets.push(Snippet {
                    at_ms,
                    text: snippet_around(text, terms),
                });
            }
            if !snippets.is_empty() {
                matched_in.push("text".to_string());
            }
        }
        _ => {
            // Legacy: a `.txt` with no sidecar, or a sidecar holding only marks.
            if let Ok(text) = fs::read_to_string(siblings.sidecar("txt")) {
                for line in text.lines() {
                    if snippets.len() >= MAX_SNIPPETS {
                        break;
                    }
                    if matches(line, terms) {
                        snippets.push(Snippet {
                            at_ms: None,
                            text: snippet_around(line, terms),
                        });
                    }
                }
                if !snippets.is_empty() {
                    matched_in.push("text".to_string());
                }
            }
        }
    }

    // 3. Mark labels — text the user typed themselves, so worth as much as speech.
    let mark_hit = sidecar
        .as_ref()
        .and_then(|doc| doc.get("marks"))
        .and_then(|v| v.as_array())
        .map(|marks| {
            marks.iter().any(|mark| {
                mark.get("label")
                    .and_then(|v| v.as_str())
                    .is_some_and(|label| matches(label, terms))
            })
        })
        .unwrap_or(false);
    if mark_hit {
        matched_in.push("marks".to_string());
    }

    // 4. The summary, across the three fields that hold prose.
    let summary_hit = sidecar
        .as_ref()
        .and_then(|doc| doc.get("summary"))
        .map(|summary| {
            let narrative = summary
                .get("narrative")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let points = summary
                .get("key_points")
                .and_then(|v| v.as_array())
                .map(|points| {
                    points
                        .iter()
                        .filter_map(|p| p.as_str())
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or_default();
            let actions = summary
                .get("action_items")
                .and_then(|v| v.as_array())
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item.get("text").and_then(|v| v.as_str()))
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or_default();
            matches(&format!("{narrative} {points} {actions}"), terms)
        })
        .unwrap_or(false);
    if summary_hit {
        matched_in.push("summary".to_string());
    }

    if matched_in.is_empty() {
        return None;
    }

    Some(SearchHit {
        path: audio.to_string_lossy().to_string(),
        name,
        modified_secs: meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0),
        duration_ms: crate::encode::duration_ms(audio),
        snippets,
        matched_in,
    })
}

/// Split from the command so it can be exercised against a temp directory, the
/// same shape `scan_recordings` uses.
pub(crate) fn search_in(dir: &Path, query: &str) -> Result<Vec<SearchHit>, String> {
    let terms = terms_of(query);
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    let mut hits: Vec<SearchHit> = crate::recording_audio_paths(dir)?
        .iter()
        .filter_map(|audio| search_one(audio, &terms))
        .collect();
    // Same order as the listing. Ranking by relevance would mean inventing a score
    // with nothing to validate it against; recency is an order this drawer already
    // taught the user.
    hits.sort_by(|a, b| b.modified_secs.cmp(&a.modified_secs));
    Ok(hits)
}

/// An empty query returns nothing rather than everything: the frontend reads that
/// as "show the normal listing", and returning the whole library would ship it
/// across IPC for nothing.
#[tauri::command]
pub fn search_recordings(query: String) -> Result<Vec<SearchHit>, String> {
    search_in(&crate::recording_dir()?, &query)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rekk-search-{tag}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn t(query: &str) -> Vec<String> {
        terms_of(query)
    }

    #[test]
    fn accents_fold_but_the_enye_does_not() {
        assert_eq!(normalize("Grabación ÁÉÍÓÚ"), "grabacion aeiou");
        assert!(matches("grabación", &t("grabacion")));
        assert!(matches("grabacion", &t("grabación")));
        // The line this draws on purpose (plan 17 §3.4).
        assert!(!matches("ano", &t("año")));
        assert!(!matches("año", &t("ano")));
    }

    #[test]
    fn every_term_must_appear() {
        let text = "hablamos de la factura de marzo";
        assert!(matches(text, &t("factura marzo")));
        assert!(matches(text, &t("marzo factura")));
        assert!(!matches(text, &t("factura abril")));
        // An empty query is not "match everything".
        assert!(!matches(text, &t("   ")));
    }

    #[test]
    fn snippets_are_cut_on_word_boundaries() {
        let long = format!("{} factura {}", "palabra ".repeat(30), "otra ".repeat(30));
        let snippet = snippet_around(&long, &t("factura"));

        assert!(snippet.contains("factura"), "{snippet}");
        assert!(snippet.starts_with('…'), "{snippet}");
        assert!(snippet.ends_with('…'), "{snippet}");
        assert!(
            snippet.chars().count() <= SNIPPET_PAD * 2 + 2,
            "snippet too long: {snippet}"
        );
        // No half words at either edge.
        let inner = snippet.trim_matches('…').trim();
        assert!(inner.split_whitespace().all(|w| ["palabra", "factura", "otra"].contains(&w)),
            "a word was sliced: {snippet}");
    }

    #[test]
    fn a_short_text_is_returned_whole_without_ellipses() {
        assert_eq!(snippet_around("hola factura", &t("factura")), "hola factura");
    }

    /// `to_lowercase` is one-to-many for a few characters, so the normalized string
    /// can hold more chars than the original. The offsets must survive it rather
    /// than slice out of bounds.
    #[test]
    fn a_one_to_many_lowercase_does_not_slice_out_of_bounds() {
        // 'İ' (U+0130) lowercases to two chars, so `normalize` grows the string.
        let text = "İİİ factura İİİ";
        let snippet = snippet_around(text, &t("factura"));
        assert!(snippet.contains("factura"), "{snippet}");

        // And the degenerate case: every character grows, and the term is at the end.
        let grown = "İ".repeat(80) + " factura";
        assert!(snippet_around(&grown, &t("factura")).contains("factura"));
        // No match at all still returns something printable rather than panicking.
        assert!(!snippet_around(&grown, &t("inexistente")).is_empty());
    }

    #[test]
    fn a_sidecar_match_carries_the_timestamp_and_the_txt_does_not() {
        let dir = temp_dir("timestamps");
        let wav = dir.join("rek-1.wav");
        fs::write(&wav, b"").expect("wav");
        fs::write(
            dir.join("rek-1.json"),
            r#"{"version":1,"audio":"rek-1.wav","created_at":"","duration_ms":0,
                "model":"small","language":"es","channels":{"mic":true,"system":true},
                "segments":[{"index":0,"start":12.5,"end":14.0,"text":"la factura de marzo"}]}"#,
        )
        .expect("sidecar");

        let legacy = dir.join("rek-0.wav");
        fs::write(&legacy, b"").expect("legacy wav");
        fs::write(dir.join("rek-0.txt"), "otra factura distinta").expect("txt");

        let hits = search_in(&dir, "factura").expect("search");
        assert_eq!(hits.len(), 2, "both recordings should match");

        let with_sidecar = hits.iter().find(|h| h.name == "rek-1.wav").expect("sidecar hit");
        assert_eq!(with_sidecar.snippets[0].at_ms, Some(12_500));
        assert_eq!(with_sidecar.matched_in, vec!["text"]);

        let legacy_hit = hits.iter().find(|h| h.name == "rek-0.wav").expect("legacy hit");
        assert_eq!(legacy_hit.snippets[0].at_ms, None);
    }

    #[test]
    fn marks_summaries_and_names_are_searchable() {
        let dir = temp_dir("fields");
        let wav = dir.join("rek-2.wav");
        fs::write(&wav, b"").expect("wav");
        fs::write(
            dir.join("rek-2.json"),
            r#"{"version":1,"audio":"rek-2.wav","created_at":"","duration_ms":0,
                "model":"small","language":"es","channels":{"mic":true,"system":true},
                "segments":[],
                "marks":[{"at_ms":1000,"label":"presupuesto"}],
                "summary":{"narrative":"Hablamos del roadmap","key_points":["cerrar el trimestre"],
                           "action_items":[{"text":"mandar el contrato","owner":"Ana"}]}}"#,
        )
        .expect("sidecar");

        assert_eq!(
            search_in(&dir, "presupuesto").expect("search")[0].matched_in,
            vec!["marks"]
        );
        assert_eq!(
            search_in(&dir, "roadmap").expect("search")[0].matched_in,
            vec!["summary"]
        );
        assert_eq!(
            search_in(&dir, "contrato").expect("search")[0].matched_in,
            vec!["summary"]
        );
        assert_eq!(
            search_in(&dir, "rek-2").expect("search")[0].matched_in,
            vec!["name"]
        );
        assert!(search_in(&dir, "inexistente").expect("search").is_empty());
    }

    /// An import shows its original file name in the drawer, so that is the name a
    /// search has to find it by.
    #[test]
    fn an_import_is_found_by_its_original_name() {
        let dir = temp_dir("import-name");
        let wav = dir.join("rekk-import-1.wav");
        fs::write(&wav, b"").expect("wav");
        fs::write(
            dir.join("rekk-import-1.json"),
            r#"{"version":1,"audio":"rekk-import-1.wav","created_at":"","duration_ms":0,
                "model":"","language":"","channels":{"mic":false,"system":false},
                "segments":[],"source":"imported",
                "import":{"original_name":"entrevista-cliente.mp3","original_path":"/tmp/x.mp3",
                          "original_format":"mp3","imported_at":""}}"#,
        )
        .expect("sidecar");

        let hits = search_in(&dir, "entrevista").expect("search");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].matched_in, vec!["name"]);
    }

    /// Same rule as the listing: an interrupted conversion is one recording, not two.
    #[test]
    fn a_half_finished_conversion_is_one_hit() {
        let dir = temp_dir("dedupe");
        for ext in ["wav", "flac"] {
            fs::write(dir.join(format!("rek-3.{ext}")), b"").expect("audio");
        }
        fs::write(dir.join("rek-3.txt"), "la factura").expect("txt");

        let hits = search_in(&dir, "factura").expect("search");
        assert_eq!(hits.len(), 1, "the WAV and the FLAC both listed");
        assert!(hits[0].name.ends_with(".flac"));
    }

    #[test]
    fn folder_recordings_are_searched_too() {
        let dir = temp_dir("folders");
        let folder = dir.join("rek-4");
        fs::create_dir_all(&folder).expect("folder");
        fs::write(folder.join("rek-4.wav"), b"").expect("wav");
        fs::write(folder.join("rek-4.txt"), "la factura de abril").expect("txt");

        let hits = search_in(&dir, "abril").expect("search");
        assert_eq!(hits.len(), 1);
        assert!(hits[0].path.ends_with("rek-4/rek-4.wav"), "{}", hits[0].path);
    }

    #[test]
    fn an_empty_query_returns_nothing() {
        let dir = temp_dir("empty-query");
        fs::write(dir.join("rek-5.wav"), b"").expect("wav");
        fs::write(dir.join("rek-5.txt"), "cualquier cosa").expect("txt");

        assert!(search_in(&dir, "").expect("search").is_empty());
        assert!(search_in(&dir, "   ").expect("search").is_empty());
    }

    #[test]
    fn at_most_three_snippets_per_recording() {
        let dir = temp_dir("snippet-cap");
        fs::write(dir.join("rek-6.wav"), b"").expect("wav");
        fs::write(
            dir.join("rek-6.txt"),
            "factura\nfactura\nfactura\nfactura\nfactura",
        )
        .expect("txt");

        let hits = search_in(&dir, "factura").expect("search");
        assert_eq!(hits[0].snippets.len(), MAX_SNIPPETS);
    }
}
