export const defaults = {
  language: "system",
  codec: "h264", preset: "standard", fps: 60, save_dir: "C:\\Videos",
  start_countdown: false, with_audio: true, with_cursor: true, minimize_on_start: true, minimize_to_tray: false,
  hotkey_enabled: true, hotkey: "Ctrl+Shift+F9",
  auto_update: true,
};
export const idle = {
  recording: false, elapsed_ms: 0, settings: null, saved_path: null, error: null, saved_by_hotkey: false,
  stopped_by_time_limit: false, warning: null, session_serial: 0, failure_serial: 0, from_cli: false,
  failed_confirmation: null, confirmation_error: null,
};
export const savedFile = "C:\\Videos\\out.mp4";
// calls keeps command names; invocations also keeps each call's arguments.
export const mock = {
  calls: [], invocations: [], handlers: new Map(), settings: { ...defaults }, status: { ...idle },
  acknowledgedFailureSerials: [],
  platform: "Win32", update: null, hotkeyRegistered: false, hotkeyKeyLabel: null, hotkeyRevision: 0,
};
export function reset() {
  mock.hotkeyRevision = 0;
  mock.calls.length = 0;
  mock.invocations.length = 0;
  mock.acknowledgedFailureSerials.length = 0;
  mock.handlers.clear();
  mock.settings = { ...defaults };
  mock.status = { ...idle };
  mock.platform = "Win32";
  mock.update = null;
  mock.hotkeyRegistered = false;
  mock.hotkeyKeyLabel = null;
}

export function hotkeyStatus() {
  const { hotkey, hotkey_enabled } = mock.settings;
  return { hotkey, hotkey_enabled, registered: mock.hotkeyRegistered, key_label: mock.hotkeyKeyLabel };
}

// Windows virtual keys that the tests press.
const keyNames = {
  33: "PageUp", 34: "PageDown", 35: "End", 36: "Home", 65: "KeyA", 82: "KeyR",
  116: "F5", 124: "F13", 187: "Equal",
};

export function startMockRecording(expected) {
  const { session_serial, failure_serial } = mock.status;
  if (expected &&
      (expected.session_serial !== session_serial || expected.failure_serial !== failure_serial ||
       expected.failed_confirmation !== mock.status.failed_confirmation)) {
    return { ...mock.status };
  }
  if (mock.status.recording) throw new Error("Already recording");
  mock.status = { ...idle, recording: true, session_serial: session_serial + 1, failure_serial };
  return { ...mock.status };
}

export function failMockStart(error) {
  const { session_serial, failure_serial } = mock.status;
  mock.status = { ...idle, session_serial, failure_serial: failure_serial + 1, error };
  return { ...mock.status };
}

export function completeMockRecording(result) {
  mock.status = {
    ...idle,
    session_serial: mock.status.session_serial,
    failure_serial: mock.status.failure_serial + (result.error ? 1 : 0),
    settings: mock.status.settings,
    from_cli: mock.status.from_cli,
    ...result,
  };
  return { ...mock.status };
}

export function applyHotkeyTarget({ revision }) {
  const applied = revision === mock.hotkeyRevision;
  if (applied) mock.hotkeyRevision++;
  return { applied, revision: mock.hotkeyRevision };
}

export class Channel {
  constructor(onmessage) {
    this.onmessage = onmessage;
  }
}

export async function invoke(command, args) {
  mock.calls.push(command);
  mock.invocations.push({ command, args });
  if (mock.handlers.has(command)) return mock.handlers.get(command)(args);
  switch (command) {
    case "system_locale": return "en";
    case "get_settings": return { ...mock.settings };
    case "list_monitors": return [{
      index: 1, name: "Monitor", width: 1920, height: 1080, primary: true,
      ...(mock.platform.startsWith("Win") ? { devicePath: "" } : {}),
    }];
    case "list_windows": return [{ hwnd: 42, title: "Window" }];
    case "recording_status": return { finalizing: false, ...mock.status };
    case "acknowledge_recording_failure":
      mock.acknowledgedFailureSerials.push(args.failureSerial);
      return;
    case "start_recording": return startMockRecording(args.expected);
    case "stop_recording":
      if (args.sessionSerial === mock.status.session_serial && mock.status.recording) {
        return completeMockRecording({ saved_path: savedFile });
      }
      return { ...mock.status };
    case "update_status": return mock.update && { ...mock.update };
    case "update_settings": {
      const { hotkey, hotkey_enabled } = mock.settings;
      mock.settings = { ...args.settings, hotkey };
      if (hotkey_enabled !== mock.settings.hotkey_enabled) {
        mock.hotkeyRegistered = mock.settings.hotkey_enabled;
      }
      return hotkeyStatus();
    }
    case "apply_hotkey":
      mock.settings.hotkey = args.hotkey;
      mock.hotkeyRegistered = mock.settings.hotkey_enabled;
      return hotkeyStatus();
    case "begin_hotkey_capture":
      mock.hotkeyRegistered = false;
      return hotkeyStatus();
    case "end_hotkey_capture":
      mock.hotkeyRegistered = mock.settings.hotkey_enabled;
      return hotkeyStatus();
    case "hotkey_key_name": return keyNames[args.virtualKey] ?? null;
    case "hotkey_key_label": return mock.hotkeyKeyLabel;
    case "select_region": return null;
    case "restart_for_update":
    case "open_release_page":
    case "finish_region_select":
    case "region_loupe_hidden": return;
    case "set_hotkey_target": return applyHotkeyTarget(args);
    case "confirm_hotkey_start": return;
    default: throw new Error(`Unexpected Tauri command: ${command}`);
  }
}
export function getCurrentWindow() {
  return {
    isMaximized: async () => false, onResized: async () => () => {},
    minimize: async () => {}, toggleMaximize: async () => {}, close: async () => {},
  };
}
