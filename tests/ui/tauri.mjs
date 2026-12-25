export const defaults = {
  language: "system",
  codec: "h264", preset: "standard", fps: 60, save_dir: "C:\\Videos",
  start_countdown: false, with_audio: true, with_cursor: true, minimize_on_start: true, minimize_to_tray: false,
  hotkey_enabled: true, hotkey: "Ctrl+Shift+F9",
  auto_update: true,
};
export const idle = {
  recording: false, elapsed_ms: 0, settings: null, saved_path: null, error: null, saved_by_hotkey: false,
  stopped_by_time_limit: false, warning: null, failure_serial: 0, from_cli: false,
};
// calls keeps command names; invocations also keeps each call's arguments.
export const mock = {
  calls: [], invocations: [], handlers: new Map(), settings: { ...defaults }, status: { ...idle },
  platform: "Win32", update: null,
};
export function reset() {
  mock.calls.length = 0;
  mock.invocations.length = 0;
  mock.handlers.clear();
  mock.settings = { ...defaults };
  mock.status = { ...idle };
  mock.platform = "Win32";
  mock.update = null;
}
export async function invoke(command, args) {
  mock.calls.push(command);
  mock.invocations.push({ command, args });
  if (mock.handlers.has(command)) return mock.handlers.get(command)(args);
  switch (command) {
    case "system_locale": return "en";
    case "get_settings": return { ...mock.settings };
    case "list_monitors": return [{ index: 1, name: "Monitor", width: 1920, height: 1080, primary: true }];
    case "list_windows": return [{ hwnd: 42, title: "Window" }];
    case "recording_status": return { ...mock.status };
    case "update_status": return mock.update && { ...mock.update };
    case "update_settings": mock.settings = { ...args.settings }; return;
    case "apply_hotkey": mock.settings.hotkey = args.hotkey; return { ...mock.settings };
    case "select_region": return null;
    case "restart_for_update":
    case "open_release_page":
    case "start_recording":
    case "finish_region_select":
    case "set_hotkey_target":
    case "begin_hotkey_capture":
    case "end_hotkey_capture": return;
    default: throw new Error(`Unexpected Tauri command: ${command}`);
  }
}
export function getCurrentWindow() {
  return {
    isMaximized: async () => false, onResized: async () => () => {},
    minimize: async () => {}, toggleMaximize: async () => {}, close: async () => {},
  };
}
