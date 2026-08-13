import { test } from "node:test";
import assert from "node:assert/strict";

import { formatTime } from "../src/format.ts";

// Plan 14 §7.2. The pinned strip has room for `MM:SS` and nothing else, so the
// padding and the hour-less minutes are the whole readout.

test("elapsed time reads as zero-padded MM:SS", () => {
  assert.equal(formatTime(0).ms, "00:00");
  assert.equal(formatTime(999).ms, "00:00");
  assert.equal(formatTime(1_000).ms, "00:01");
  assert.equal(formatTime(61_000).ms, "01:01");
  assert.equal(formatTime(59_999).ms, "00:59");
  assert.equal(formatTime(600_000).ms, "10:00");
});

test("past an hour the minutes keep counting instead of wrapping", () => {
  assert.equal(formatTime(3_600_000).ms, "60:00");
  assert.equal(formatTime(7_265_000).ms, "121:05");
});

test("the tenth of a second is the digit after the second", () => {
  assert.equal(formatTime(0).tenth, 0);
  assert.equal(formatTime(1_450).tenth, 4);
  assert.equal(formatTime(1_990).tenth, 9);
});
