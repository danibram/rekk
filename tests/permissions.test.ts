import { test } from "node:test";
import assert from "node:assert/strict";
import { permissionStep, shouldShowGuide, type PermissionStatus } from "../src/permissions.ts";

const initial: PermissionStatus = { audio_only: false, audio_verified: false, mic_permission: "not_determined", screen_permission: "not_granted" };
const micOnly: PermissionStatus = { ...initial, mic_permission: "authorized" };
const both: PermissionStatus = { ...micOnly, screen_permission: "authorized" };

test("the guide opens automatically only for missing permissions on first use", () => {
  assert.equal(shouldShowGuide(initial, false), true);
  assert.equal(shouldShowGuide(micOnly, false), true);
  assert.equal(shouldShowGuide({ ...both, mic_permission: "denied" }, false), true);
  assert.equal(shouldShowGuide(initial, true), false);
  assert.equal(shouldShowGuide(both, false), false);
});

test("only an undecided microphone permission offers a prompt", () => {
  assert.equal(permissionStep(initial), "request-mic");
  assert.equal(permissionStep({ ...initial, mic_permission: "denied" }), "mic-settings");
  assert.equal(permissionStep({ ...initial, mic_permission: "unknown" }), "mic-settings");
  assert.equal(permissionStep({ ...initial, mic_permission: "restricted" }), "restricted-mic");
});

test("screen access falls back to Settings until macOS reports both grants", () => {
  assert.equal(permissionStep(micOnly), "request-screen");
  assert.equal(permissionStep(micOnly, true), "screen-settings");
  assert.equal(permissionStep(both, true), "done");
  assert.equal(permissionStep(both), "done");
  assert.equal(permissionStep({ ...both, mic_permission: "denied" }, true), "mic-settings");
});

test("audio taps need a signal check, independent of screen access", () => {
  for (const legacy of [micOnly, both]) {
    const tap = { ...legacy, audio_only: true };
    assert.equal(permissionStep(tap, true), "request-audio");
    assert.equal(permissionStep(tap, false, true), "audio-settings");
    const verified = { ...tap, audio_verified: true };
    assert.equal(permissionStep(verified), "done");
    assert.equal(shouldShowGuide(verified, false), false);
    assert.equal(permissionStep({ ...verified, mic_permission: "denied" }), "mic-settings");
  }
});

test("resume an interrupted guide after macOS relaunches the app", () => {
  assert.equal(shouldShowGuide({ ...micOnly, audio_only: true }, true, true), true);
  assert.equal(shouldShowGuide(both, true, true), true);
  assert.equal(shouldShowGuide({ ...micOnly, audio_only: true }, true, false), false);
});
