import { test } from "node:test";
import assert from "node:assert/strict";

import {
  resizeSteps,
  WINDOW_CLOSED,
  WINDOW_FLOOR,
  WINDOW_MINI,
  WINDOW_OPEN,
} from "../src/window.ts";

// Plan 14 §7.1. Inverted, the window silently stops at the declared 360x200 and
// the whole mini mode looks broken with nothing in the logs to say why.

test("shrinking to the mini strip lowers the floor before asking for the size", () => {
  assert.deepEqual(resizeSteps(WINDOW_MINI), [
    { call: "setMinSize", size: WINDOW_MINI },
    { call: "setSize", size: WINDOW_MINI },
  ]);
});

test("restoring asks for the size before raising the floor back", () => {
  assert.deepEqual(resizeSteps(WINDOW_CLOSED), [
    { call: "setSize", size: WINDOW_CLOSED },
    { call: "setMinSize", size: WINDOW_FLOOR },
  ]);
  assert.deepEqual(resizeSteps(WINDOW_OPEN), [
    { call: "setSize", size: WINDOW_OPEN },
    { call: "setMinSize", size: WINDOW_FLOOR },
  ]);
});

test("the mini strip is the only shape that needs the floor lowered", () => {
  assert.ok(WINDOW_MINI.width < WINDOW_FLOOR.width);
  assert.ok(WINDOW_MINI.height < WINDOW_FLOOR.height);
  for (const shape of [WINDOW_CLOSED, WINDOW_OPEN]) {
    assert.ok(shape.width >= WINDOW_FLOOR.width);
    assert.ok(shape.height >= WINDOW_FLOOR.height);
  }
});
