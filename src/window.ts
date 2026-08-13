/**
 * The shapes the window takes, and the order the window calls have to be made
 * in to get there.
 *
 * Kept out of `App.tsx` because the ordering rule below is the one part of the
 * resize that can be checked without a window to resize (plan 14 §7.1).
 */

export type WindowSize = { width: number; height: number };
export type ResizeCall = { call: "setMinSize" | "setSize"; size: WindowSize };

export const WINDOW_CLOSED: WindowSize = { width: 472, height: 240 };
export const WINDOW_OPEN: WindowSize = { width: 472, height: 700 };

/**
 * The pinned strip (plan 14 §3.1): brand, live wave, MM:SS, record/stop, mark,
 * capture and unpin on a single row. The wave is the elastic element, so this
 * width decides how many of its columns fit, not whether the rest fits.
 */
export const WINDOW_MINI: WindowSize = { width: 344, height: 40 };

/** `minWidth` / `minHeight` as declared in `tauri.conf.json`. */
export const WINDOW_FLOOR: WindowSize = { width: 360, height: 200 };

/**
 * The ordered window calls that take the window to `target`.
 *
 * The order is load-bearing. A `setSize` below the minimum currently in force
 * is clamped silently — no exception, no rejected promise — so the call that
 * would do the clamping always goes last: lower the floor before shrinking
 * under it, restore the size before raising the floor back.
 */
export function resizeSteps(target: WindowSize): ResizeCall[] {
  const belowFloor =
    target.width < WINDOW_FLOOR.width || target.height < WINDOW_FLOOR.height;
  const min: ResizeCall = {
    call: "setMinSize",
    size: belowFloor ? target : WINDOW_FLOOR,
  };
  const size: ResizeCall = { call: "setSize", size: target };
  return belowFloor ? [min, size] : [size, min];
}
