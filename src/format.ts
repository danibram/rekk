/**
 * Elapsed recording time, split the way the LCD renders it: `MM:SS` at full
 * size and the tenth of a second smaller beside it. The pinned strip shows only
 * the `MM:SS` half (plan 14 §3.1) — same clock, one caller less.
 *
 * Minutes are not wrapped at 60: a two-hour recording reads `120:00` rather
 * than a wrong `00:00`.
 */
export function formatTime(ms: number) {
  const total = Math.floor(ms / 1000);
  const minutes = Math.floor(total / 60)
    .toString()
    .padStart(2, "0");
  const seconds = (total % 60).toString().padStart(2, "0");
  const tenth = Math.floor((ms % 1000) / 100);
  return { ms: `${minutes}:${seconds}`, tenth };
}
