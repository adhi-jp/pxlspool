<script lang="ts">
  import { invoke } from "@tauri-apps/api/core";
  import { onMount } from "svelte";

  type MonitorInfo = {
    index: number;
    name: string;
    width: number;
    height: number;
  };

  type WindowInfo = {
    hwnd: number;
    title: string;
  };

  type CaptureTarget =
    | { kind: "monitor"; monitor_index: number }
    | { kind: "window"; hwnd: number };

  type Codec = "h264" | "hevc" | "lossless";
  type Preset = "low" | "standard" | "high";

  type AppSettings = {
    codec: Codec;
    preset: Preset;
    fps: number;
    save_dir: string;
    with_audio: boolean;
    with_cursor: boolean;
    minimize_on_start: boolean;
    hotkey_enabled: boolean;
  };

  let monitors = $state<MonitorInfo[]>([]);
  let windows = $state<WindowInfo[]>([]);
  let captureMode = $state<"monitor" | "window">("monitor");
  let selectedMonitorIndex = $state<number | undefined>(undefined);
  let selectedWindowHwnd = $state<number | undefined>(undefined);
  let settings = $state<AppSettings>({
    codec: "h264",
    preset: "standard",
    fps: 60,
    save_dir: "",
    with_audio: true,
    with_cursor: true,
    minimize_on_start: true,
    hotkey_enabled: true,
  });
  let saveDirDraft = $state("");
  let settingsLoaded = $state(false);
  let initialized = $state(false);
  let recording = $state(false);
  let busy = $state(false);
  let elapsedSeconds = $state(0);
  let savedPath = $state("");
  let savedByHotkey = $state(false);
  let errorMessage = $state("");

  let recordingStartedAt = 0;
  let elapsedTimer: ReturnType<typeof setInterval> | undefined;
  let statusTimer: ReturnType<typeof setInterval> | undefined;
  let polling = false;

  onMount(() => {
    startStatusPolling();
    void initialize();
    return stopTimers;
  });

  $effect(() => {
    if (!initialized) return;
    const target = selectedTarget();
    if (target !== undefined) {
      void invoke("set_hotkey_target", { target }).catch((error) => {
        errorMessage = formatError(error);
      });
    }
  });

  async function initialize() {
    busy = true;
    errorMessage = "";

    try {
      settings = await invoke<AppSettings>("get_settings");
      saveDirDraft = settings.save_dir;
      settingsLoaded = true;
    } catch (error) {
      errorMessage = formatError(error);
    }

    try {
      monitors = await invoke<MonitorInfo[]>("list_monitors");
      selectedMonitorIndex = monitors[0]?.index;
      await loadWindows();
    } catch (error) {
      errorMessage = formatError(error);
    }

    try {
      recording = await invoke<boolean>("is_recording");
      if (recording) startElapsedTimer();
    } catch (error) {
      errorMessage = formatError(error);
    } finally {
      busy = false;
      initialized = true;
    }
  }

  async function toggleRecording() {
    if (recording) {
      await stopRecording();
    } else {
      await startRecording();
    }
  }

  async function startRecording() {
    const target = selectedTarget();
    if (target === undefined) {
      errorMessage =
        captureMode === "monitor"
          ? "Select a monitor to record"
          : "Select a window to record";
      return;
    }

    busy = true;
    errorMessage = "";
    savedPath = "";
    savedByHotkey = false;

    try {
      await invoke("start_recording", { target });
      recording = true;
      startElapsedTimer();
    } catch (error) {
      errorMessage = formatError(error);
    } finally {
      busy = false;
    }
  }

  async function stopRecording() {
    busy = true;
    errorMessage = "";
    stopElapsedTimer();

    try {
      savedPath = await invoke<string>("stop_recording");
      savedByHotkey = false;
    } catch (error) {
      errorMessage = formatError(error);
    } finally {
      recording = false;
      busy = false;
    }
  }

  async function refreshWindows() {
    busy = true;
    errorMessage = "";

    try {
      await loadWindows();
    } catch (error) {
      errorMessage = formatError(error);
    } finally {
      busy = false;
    }
  }

  async function loadWindows() {
    const nextWindows = await invoke<WindowInfo[]>("list_windows");
    windows = nextWindows;
    if (!windows.some((win) => win.hwnd === selectedWindowHwnd)) {
      selectedWindowHwnd = windows[0]?.hwnd;
    }
  }

  function selectedTarget(): CaptureTarget | undefined {
    if (captureMode === "monitor") {
      return selectedMonitorIndex === undefined
        ? undefined
        : { kind: "monitor", monitor_index: selectedMonitorIndex };
    }
    return selectedWindowHwnd === undefined
      ? undefined
      : { kind: "window", hwnd: selectedWindowHwnd };
  }

  function targetIsSelected() {
    return selectedTarget() !== undefined;
  }

  async function changeSetting<K extends keyof AppSettings>(
    key: K,
    value: AppSettings[K],
  ) {
    settings = { ...settings, [key]: value };
    await persistSettings();
  }

  async function applySaveDir() {
    settings = { ...settings, save_dir: saveDirDraft };
    await persistSettings();
  }

  async function persistSettings() {
    busy = true;
    errorMessage = "";

    try {
      await invoke("update_settings", { settings: { ...settings } });
    } catch (error) {
      errorMessage = formatError(error);
      try {
        settings = await invoke<AppSettings>("get_settings");
        saveDirDraft = settings.save_dir;
      } catch (reloadError) {
        errorMessage = `${errorMessage} / ${formatError(reloadError)}`;
      }
    } finally {
      busy = false;
    }
  }

  async function revealSavedFile() {
    if (!savedPath) return;
    busy = true;
    errorMessage = "";
    try {
      await invoke("reveal_in_folder", { path: savedPath });
    } catch (error) {
      errorMessage = formatError(error);
    } finally {
      busy = false;
    }
  }

  function startElapsedTimer() {
    stopElapsedTimer();
    recordingStartedAt = Date.now();
    elapsedSeconds = 0;
    elapsedTimer = setInterval(() => {
      elapsedSeconds = Math.floor((Date.now() - recordingStartedAt) / 1000);
    }, 250);
  }

  function startStatusPolling() {
    if (statusTimer === undefined) {
      statusTimer = setInterval(() => void pollRecordingState(), 1000);
    }
  }

  function stopElapsedTimer() {
    if (elapsedTimer !== undefined) {
      clearInterval(elapsedTimer);
      elapsedTimer = undefined;
    }
  }

  function stopTimers() {
    stopElapsedTimer();
    if (statusTimer !== undefined) {
      clearInterval(statusTimer);
      statusTimer = undefined;
    }
  }

  async function pollRecordingState() {
    if (polling || busy) return;
    polling = true;

    try {
      const active = await invoke<boolean>("is_recording");
      if (active) {
        if (!recording) {
          recording = true;
          savedPath = "";
          savedByHotkey = false;
          startElapsedTimer();
        }
        return;
      }

      const lastPath = await invoke<string | null>("last_saved_path");
      if (recording) {
        stopElapsedTimer();
        recording = false;
        if (lastPath) {
          savedPath = lastPath;
          savedByHotkey = true;
        } else {
          busy = true;
          try {
            savedPath = await invoke<string>("stop_recording");
            savedByHotkey = false;
          } catch (error) {
            errorMessage = formatError(error);
          } finally {
            busy = false;
          }
        }
      } else if (lastPath && lastPath !== savedPath) {
        savedPath = lastPath;
        savedByHotkey = true;
      }
    } catch (error) {
      errorMessage = formatError(error);
    } finally {
      polling = false;
    }
  }

  function formatElapsed(seconds: number) {
    const minutes = Math.floor(seconds / 60);
    const remainder = seconds % 60;
    return `${minutes.toString().padStart(2, "0")}:${remainder
      .toString()
      .padStart(2, "0")}`;
  }

  function formatError(error: unknown) {
    return error instanceof Error ? error.message : String(error);
  }
</script>

<main class="container">
  <h1>pixelspool</h1>

  <fieldset class="panel" disabled={busy || recording}>
    <legend>Recording target</legend>
    <div class="mode-options">
      <label>
        <input type="radio" value="monitor" bind:group={captureMode} />
        Monitor
      </label>
      <label>
        <input type="radio" value="window" bind:group={captureMode} />
        Window
      </label>
    </div>

    {#if captureMode === "monitor"}
      <label for="monitor">Monitor to record</label>
      <select
        id="monitor"
        bind:value={selectedMonitorIndex}
        disabled={monitors.length === 0}
      >
        {#if monitors.length === 0}
          <option value={undefined}>No monitors found</option>
        {:else}
          {#each monitors as monitor (monitor.index)}
            <option value={monitor.index}>
              {monitor.name} ({monitor.width} × {monitor.height})
            </option>
          {/each}
        {/if}
      </select>
    {:else}
      <label for="window">Window to record</label>
      <div class="inline">
        <select
          id="window"
          bind:value={selectedWindowHwnd}
          disabled={windows.length === 0}
        >
          {#if windows.length === 0}
            <option value={undefined}>No windows found</option>
          {:else}
            {#each windows as win (win.hwnd)}
              <option value={win.hwnd}>{win.title}</option>
            {/each}
          {/if}
        </select>
        <button type="button" class="secondary" onclick={refreshWindows}>Refresh</button>
      </div>
    {/if}
  </fieldset>

  <fieldset class="panel settings" disabled={busy || recording || !settingsLoaded}>
    <legend>Settings</legend>

    <label for="codec">Codec</label>
    <select
      id="codec"
      value={settings.codec}
      onchange={(event) =>
        void changeSetting("codec", event.currentTarget.value as Codec)}
    >
      <option value="h264">H.264 (MP4)</option>
      <option value="hevc">HEVC (MP4)</option>
      <option value="lossless">Lossless (MKV)</option>
    </select>

    <label for="preset">Quality preset</label>
    <select
      id="preset"
      value={settings.preset}
      disabled={settings.codec === "lossless"}
      onchange={(event) =>
        void changeSetting("preset", event.currentTarget.value as Preset)}
    >
      <option value="low">Low</option>
      <option value="standard">Standard</option>
      <option value="high">High</option>
    </select>

    <label for="fps">Frame rate</label>
    <select
      id="fps"
      value={settings.fps}
      onchange={(event) =>
        void changeSetting("fps", Number(event.currentTarget.value))}
    >
      <option value={30}>30 fps</option>
      <option value={60}>60 fps</option>
    </select>

    <label for="save-dir">Save folder</label>
    <div class="inline">
      <input id="save-dir" type="text" bind:value={saveDirDraft} />
      <button type="button" class="secondary" onclick={applySaveDir}>Apply</button>
    </div>

    <label class="checkbox">
      <input
        type="checkbox"
        checked={settings.with_cursor}
        onchange={(event) =>
          void changeSetting("with_cursor", event.currentTarget.checked)}
      />
      Include cursor
    </label>

    <label class="checkbox">
      <input
        type="checkbox"
        checked={settings.with_audio}
        onchange={(event) =>
          void changeSetting("with_audio", event.currentTarget.checked)}
      />
      Record system audio
    </label>

    <label class="checkbox">
      <input
        type="checkbox"
        checked={settings.minimize_on_start}
        onchange={(event) =>
          void changeSetting("minimize_on_start", event.currentTarget.checked)}
      />
      Minimize when recording starts
    </label>

    <label class="checkbox">
      <input
        type="checkbox"
        checked={settings.hotkey_enabled}
        onchange={(event) =>
          void changeSetting("hotkey_enabled", event.currentTarget.checked)}
      />
      Enable hotkey (Ctrl+Shift+F9)
    </label>
  </fieldset>

  <button
    class:stop={recording}
    disabled={busy || (!recording && !targetIsSelected())}
    onclick={toggleRecording}
  >
    {busy ? "Processing…" : recording ? "Stop recording" : "Start recording"}
  </button>

  {#if recording && !busy}
    <p class="recording" aria-live="polite">
      <span class="dot" aria-hidden="true"></span>
      Recording {formatElapsed(elapsedSeconds)}
    </p>
  {/if}

  {#if savedPath}
    <div class="saved-row" aria-live="polite">
      <p class="saved">
        {savedByHotkey ? "Stopped by the hotkey. Saved to:" : "Saved to:"}
        {savedPath}
      </p>
      <button
        type="button"
        class="secondary"
        disabled={busy || recording}
        onclick={revealSavedFile}
      >
        Open folder
      </button>
    </div>
  {/if}

  {#if errorMessage}
    <p class="error" role="alert">{errorMessage}</p>
  {/if}
</main>

<style>
  :root {
    font-family: Inter, Avenir, Helvetica, Arial, sans-serif;
    color: #1f2937;
    background: #f6f6f6;
    font-synthesis: none;
    text-rendering: optimizeLegibility;
  }

  .container {
    width: min(36rem, calc(100% - 3rem));
    margin: 0 auto;
    padding: 3rem 0;
    display: grid;
    gap: 1rem;
  }

  h1 {
    margin: 0 0 0.5rem;
    text-align: center;
  }

  label,
  legend {
    font-weight: 600;
  }

  .panel {
    margin: 0;
    padding: 1rem;
    border: 1px solid #d7dee8;
    border-radius: 0.75rem;
    display: grid;
    gap: 0.75rem;
    min-width: 0;
  }

  .settings {
    background: rgba(255, 255, 255, 0.5);
  }

  .mode-options,
  .inline,
  .checkbox,
  .saved-row {
    display: flex;
    align-items: center;
    gap: 0.75rem;
    min-width: 0;
  }

  .mode-options label,
  .checkbox {
    font-weight: 400;
  }

  .inline select,
  .inline input,
  .saved {
    min-width: 0;
    flex: 1;
  }

  select,
  input[type="text"],
  button {
    border: 1px solid #cbd5e1;
    border-radius: 0.5rem;
    padding: 0.75rem;
    font: inherit;
    background: white;
  }

  button {
    border-color: #2563eb;
    color: white;
    background: #2563eb;
    cursor: pointer;
  }

  button.secondary {
    flex: none;
    color: #1d4ed8;
    background: white;
  }

  button.stop {
    border-color: #dc2626;
    background: #dc2626;
  }

  button:disabled,
  fieldset:disabled {
    cursor: default;
    opacity: 0.6;
  }

  p {
    margin: 0;
  }

  .recording {
    display: flex;
    align-items: center;
    justify-content: center;
    gap: 0.5rem;
    font-variant-numeric: tabular-nums;
  }

  .dot {
    width: 0.65rem;
    height: 0.65rem;
    border-radius: 50%;
    background: #dc2626;
  }

  .saved {
    overflow-wrap: anywhere;
  }

  .error {
    color: #dc2626;
  }

  @media (prefers-color-scheme: dark) {
    :root {
      color: #f3f4f6;
      background: #202124;
    }

    .panel {
      border-color: #4b5563;
    }

    .settings {
      background: rgba(48, 49, 54, 0.55);
    }

    select,
    input[type="text"],
    button.secondary {
      color: #f3f4f6;
      background: #303136;
    }
  }
</style>
