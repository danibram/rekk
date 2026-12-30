export const GUIDE_PENDING = "rekk.permissionGuidePending";
export const SCREEN_REQUESTED = "rekk.screenRequested";

export type PermissionStatus = {
  mic_permission: "authorized" | "denied" | "not_determined" | "restricted" | "unknown";
  audio_only: boolean;
  audio_verified: boolean;
  screen_permission: "authorized" | "not_granted";
};

export function permissionStep(status: PermissionStatus, screenRequested = false, audioAttempted = false) {
  switch (status.mic_permission) {
    case "not_determined":
      return "request-mic";
    case "restricted":
      return "restricted-mic";
    case "denied":
    case "unknown":
      return "mic-settings";
    case "authorized":
      if (status.audio_only) {
        if (status.audio_verified) return "done";
        return audioAttempted ? "audio-settings" : "request-audio";
      }
      if (status.screen_permission === "authorized") return "done";
      return screenRequested ? "screen-settings" : "request-screen";
  }
}

export function shouldShowGuide(status: PermissionStatus, seen: boolean, pending = false) {
  return pending || (!seen && permissionStep(status) !== "done");
}
