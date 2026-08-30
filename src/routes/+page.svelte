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

  // Only on WebView2 with base-select support (Chromium 135+), place inside <select>
  // a <button><selectedcontent>. Where it is unsupported, keep the traditional native select
  // (older parsers discard a <button> inside <select>, so writing it directly in the template
  // breaks the anchor resolution of Svelte).
  const supportsBaseSelect = CSS.supports("appearance", "base-select");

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
      <div class="field">
        <label for="monitor">Monitor to record</label>
        <select
          id="monitor"
          bind:value={selectedMonitorIndex}
          disabled={monitors.length === 0}
        >
          {#if supportsBaseSelect}
            <button type="button"><selectedcontent></selectedcontent></button>
          {/if}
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
      </div>
    {:else}
      <div class="field">
        <label for="window">Window to record</label>
        <div class="inline">
          <select
            id="window"
            bind:value={selectedWindowHwnd}
            disabled={windows.length === 0}
          >
            {#if supportsBaseSelect}
              <button type="button"><selectedcontent></selectedcontent></button>
            {/if}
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
      </div>
    {/if}
  </fieldset>

  <fieldset class="panel settings" disabled={busy || recording || !settingsLoaded}>
    <legend>Settings</legend>

    <div class="field">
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
    </div>

    <div class="field">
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
    </div>

    <div class="field">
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
    </div>

    <div class="field field-wide">
      <label for="save-dir">Save folder</label>
      <div class="inline">
        <input id="save-dir" type="text" bind:value={saveDirDraft} />
        <button type="button" class="secondary" onclick={applySaveDir}>Apply</button>
      </div>
    </div>

    <div class="checkbox-grid">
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
    </div>
  </fieldset>

  <button
    class="record-button"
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
  :global(:root) {
    --canvas: #f3f5f8;
    --surface: #ffffff;
    --surface-subtle: #f8fafc;
    --panel-border: #d7dde5;
    --control-border: #8a94a3;
    --text: #18202b;
    --text-muted: #566274;
    --accent: #0f6cbd;
    --accent-text: #0f6cbd;
    --accent-soft: #e5f1fb;
    --accent-hover: #115ea3;
    --accent-pressed: #0c3b5e;
    --danger: #c42b1c;
    --danger-solid: #c42b1c;
    --danger-hover: #a82315;
    --danger-ring: rgb(196 43 28 / 28%);
    --success: #107c10;
    --error-bg: #fde7e9;
    --success-bg: #eaf6ea;
    --focus: #005fb8;
    --panel-shadow: 0 1px 2px rgb(16 24 40 / 6%);
    --picker-surface: var(--surface);
    --picker-shadow:
      0 12px 32px rgb(16 24 40 / 16%), 0 2px 8px rgb(16 24 40 / 10%);
    color-scheme: light;
    font-family: "Yu Gothic UI", "Segoe UI", Meiryo, sans-serif;
    color: var(--text);
    background: var(--canvas);
    font-synthesis: none;
    text-rendering: optimizeLegibility;
  }

  :global(body) {
    min-width: 20rem;
    min-height: 100vh;
    margin: 0;
    color: var(--text);
    background: var(--canvas);
    font-family: "Yu Gothic UI", "Segoe UI", Meiryo, sans-serif;
    font-size: 13px;
    font-weight: 400;
    line-height: 1.5;
  }

  .container {
    width: min(46rem, calc(100% - 2rem));
    margin: 0 auto;
    padding: 20px 0 24px;
    display: grid;
    gap: 12px;
    color: var(--text);
  }

  h1 {
    display: flex;
    align-items: center;
    gap: 10px;
    margin: 0 0 2px;
    font-size: 24px;
    font-weight: 600;
    line-height: 1.2;
    letter-spacing: -0.02em;
    text-align: left;
  }

  h1::before {
    width: 4px;
    height: 0.78em;
    border-radius: 2px;
    background: var(--accent);
    content: "";
  }

  .panel {
    min-width: 0;
    margin: 0;
    padding: 16px;
    border: 1px solid var(--panel-border);
    border-radius: 10px;
    background: var(--surface);
    box-shadow: var(--panel-shadow);
    display: grid;
    gap: 12px;
  }

  legend {
    padding: 0 8px;
    background: var(--surface);
    font-size: 13px;
    font-weight: 600;
    line-height: 1.5;
  }

  .mode-options {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 4px 20px;
    min-width: 0;
  }

  .mode-options label,
  .checkbox {
    min-height: 32px;
    display: flex;
    align-items: center;
    gap: 8px;
    color: var(--text);
    font-size: 13px;
    font-weight: 400;
    line-height: 1.5;
  }

  .field {
    min-width: 0;
    display: grid;
    gap: 6px;
  }

  .field > label {
    font-size: 12px;
    font-weight: 600;
    line-height: 1.5;
  }

  .settings {
    grid-template-columns: repeat(2, minmax(0, 1fr));
    column-gap: 16px;
    row-gap: 12px;
  }

  .field-wide {
    grid-column: 1 / -1;
  }

  .checkbox-grid {
    grid-column: 1 / -1;
    min-width: 0;
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 4px 16px;
  }

  .inline {
    min-width: 0;
    display: flex;
    align-items: center;
    gap: 8px;
  }

  select,
  input[type="text"] {
    box-sizing: border-box;
    width: 100%;
    min-width: 0;
    height: 38px;
    padding: 8px 10px;
    border: 1px solid var(--control-border);
    border-radius: 6px;
    color: var(--text);
    background: var(--surface);
    font: 400 13px/1.5 "Yu Gothic UI", "Segoe UI", Meiryo, sans-serif;
    transition:
      background-color 120ms ease-out,
      border-color 120ms ease-out,
      color 120ms ease-out,
      box-shadow 120ms ease-out;
  }

  @supports (appearance: base-select) {
    select,
    ::picker(select) {
      appearance: base-select;
    }

    select {
      /* The UA default for base-select is inline-flex + align-items: normal (stretch).
         That top-aligns the selected text and ::picker-icon within the fixed height, so center them */
      align-items: center;
      padding-block: 0;
      cursor: pointer;
    }

    select:hover:not(:disabled) {
      border-color: var(--accent);
    }

    /* The recording target selects show long external text (window titles and so on), so
       avoid the base-select default display (wrapping and overflowing the box) and
       show a single truncated line with <button><selectedcontent>.
       The UA rule `select > button:first-child { all: unset; display: contents;
       interactivity: inert !important }` gets overridden by the button rules above, so
       restore it here explicitly (the :disabled variant matches specificity, so the `button:disabled` rule
       does not win over it when the fieldset is disabled) */
    select > button,
    select > button:disabled {
      all: unset;
      display: contents;
    }

    selectedcontent {
      min-width: 0;
      flex: 1 1 auto;
      overflow: hidden;
      text-overflow: ellipsis;
      white-space: nowrap;
    }

    select::picker-icon {
      width: 12px;
      height: 12px;
      margin-inline-start: auto;
      flex: 0 0 12px;
      color: var(--text-muted);
      background: currentColor;
      content: "";
      mask: url("data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='12' height='12' viewBox='0 0 12 12'%3E%3Cpath d='m2.5 4.5 3.5 3 3.5-3' fill='none' stroke='black' stroke-width='1.5' stroke-linecap='round' stroke-linejoin='round'/%3E%3C/svg%3E") center / 12px 12px no-repeat;
      transform-origin: center;
      transition:
        color 120ms ease-out,
        transform 120ms ease-out;
    }

    select:hover:not(:disabled)::picker-icon,
    select:open::picker-icon {
      color: var(--accent-text);
    }

    select:open::picker-icon {
      transform: rotate(180deg);
    }

    ::picker(select) {
      box-sizing: border-box;
      inline-size: anchor-size(width);
      min-inline-size: anchor-size(width);
      max-inline-size: calc(100vw - 24px);
      max-block-size: min(320px, calc(100vh - 24px));
      margin-block: 4px;
      position-try-order: normal;
      padding: 4px;
      border: 1px solid var(--panel-border);
      border-radius: 9px;
      color: var(--text);
      background: var(--picker-surface);
      box-shadow: var(--picker-shadow);
      overflow-x: hidden;
      overflow-y: auto;
      opacity: 0;
      transform: translateY(-3px);
      transition:
        opacity 120ms ease-out,
        transform 120ms ease-out,
        overlay 120ms allow-discrete,
        display 120ms allow-discrete;
    }

    ::picker(select):popover-open {
      opacity: 1;
      transform: translateY(0);
    }

    select option {
      box-sizing: border-box;
      inline-size: 100%;
      min-inline-size: 0;
      max-inline-size: 100%;
      min-block-size: 34px;
      padding: 7px 9px;
      border-radius: 6px;
      display: flex;
      align-items: center;
      gap: 8px;
      color: var(--text);
      background: transparent;
      font: 400 13px/1.35 "Yu Gothic UI", "Segoe UI", Meiryo, sans-serif;
      white-space: normal;
      overflow-wrap: anywhere;
      transition:
        color 80ms ease-out,
        background-color 80ms ease-out;
    }

    select option + option {
      margin-block-start: 2px;
    }

    select option:not(:disabled):is(:hover, :focus, :focus-visible),
    select option:checked {
      color: var(--text);
      background: var(--accent-soft);
    }

    select option:checked {
      font-weight: 600;
    }

    select option::checkmark {
      margin-inline-start: auto;
      flex: none;
      order: 1;
      color: var(--accent-text);
    }

    select option:disabled,
    select option:disabled::checkmark {
      color: var(--text-muted);
      background: transparent;
    }

    @starting-style {
      ::picker(select):popover-open {
        opacity: 0;
        transform: translateY(-3px);
      }
    }
  }

  input[type="radio"],
  input[type="checkbox"] {
    width: 16px;
    height: 16px;
    margin: 0;
    flex: 0 0 16px;
    accent-color: var(--accent);
    transition:
      background-color 120ms ease-out,
      border-color 120ms ease-out,
      color 120ms ease-out,
      box-shadow 120ms ease-out;
  }

  button {
    box-sizing: border-box;
    border: 1px solid var(--accent);
    border-radius: 6px;
    color: white;
    background: var(--accent);
    font: 600 13px/1.5 "Yu Gothic UI", "Segoe UI", Meiryo, sans-serif;
    cursor: pointer;
    transition:
      background-color 120ms ease-out,
      border-color 120ms ease-out,
      color 120ms ease-out,
      box-shadow 120ms ease-out;
  }

  button:hover:not(:disabled) {
    border-color: var(--accent-hover);
    background: var(--accent-hover);
  }

  button:active:not(:disabled) {
    border-color: var(--accent-pressed);
    background: var(--accent-pressed);
    box-shadow: inset 0 1px 2px rgb(0 0 0 / 20%);
  }

  button.secondary {
    flex: none;
    height: 38px;
    padding: 0 12px;
    border-color: var(--control-border);
    color: var(--accent-text);
    background: var(--surface);
  }

  button.secondary:hover:not(:disabled) {
    border-color: var(--accent);
    color: var(--accent-hover);
    background: var(--surface-subtle);
  }

  button.secondary:active:not(:disabled) {
    border-color: var(--accent-pressed);
    color: var(--accent-pressed);
    background: var(--surface-subtle);
  }

  .inline select,
  .inline input {
    min-width: 0;
    flex: 1;
  }

  .record-button {
    width: 100%;
    height: 52px;
    padding: 0 16px;
  }

  button.stop {
    border-color: var(--danger-solid);
    background: var(--danger-solid);
    box-shadow: 0 0 0 2px var(--danger-ring);
  }

  button.stop:hover:not(:disabled) {
    border-color: var(--danger-hover);
    background: var(--danger-hover);
  }

  button.stop:active:not(:disabled) {
    border-color: var(--danger-hover);
    background: var(--danger-hover);
    box-shadow:
      0 0 0 2px var(--danger-ring),
      inset 0 1px 2px rgb(0 0 0 / 20%);
  }

  button:disabled,
  select:disabled,
  input[type="text"]:disabled {
    border-color: var(--panel-border);
    color: var(--text-muted);
    background: var(--surface-subtle);
    cursor: default;
    opacity: 1;
  }

  fieldset:disabled,
  fieldset:disabled label,
  input[type="radio"]:disabled,
  input[type="checkbox"]:disabled {
    cursor: default;
    opacity: 1;
  }

  fieldset:disabled label {
    color: var(--text-muted);
  }

  button:focus-visible,
  select:focus-visible,
  input:focus-visible {
    outline: 2px solid var(--focus);
    outline-offset: 2px;
  }

  p {
    margin: 0;
  }

  .recording {
    box-sizing: border-box;
    width: fit-content;
    height: 40px;
    padding: 0 16px;
    border: 1px solid var(--danger);
    border-radius: 999px;
    justify-self: center;
    display: flex;
    align-items: center;
    justify-content: center;
    gap: 8px;
    color: var(--danger);
    background: var(--error-bg);
    font-size: 18px;
    font-weight: 600;
    line-height: 1;
    font-variant-numeric: tabular-nums;
  }

  .dot {
    width: 9px;
    height: 9px;
    border-radius: 50%;
    flex: 0 0 9px;
    background: var(--danger);
    animation: recording-pulse 1.2s ease-in-out infinite;
  }

  .saved-row {
    min-width: 0;
    padding: 10px 12px;
    border: 1px solid var(--success);
    border-radius: 8px;
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 8px 12px;
    color: var(--text);
    background: var(--success-bg);
    animation: state-enter 160ms ease-out;
  }

  .saved {
    min-width: 0;
    flex: 1 1 20rem;
    overflow-wrap: anywhere;
  }

  .saved-row .secondary {
    margin-left: auto;
  }

  .error {
    padding: 8px 10px;
    border: 1px solid var(--danger);
    border-left-width: 3px;
    border-radius: 8px;
    color: var(--danger);
    background: var(--error-bg);
    overflow-wrap: anywhere;
    animation: state-enter 160ms ease-out;
  }

  @keyframes recording-pulse {
    0%,
    100% {
      opacity: 1;
    }

    50% {
      opacity: 0.55;
    }
  }

  @keyframes state-enter {
    from {
      opacity: 0;
      transform: translateY(2px);
    }

    to {
      opacity: 1;
      transform: translateY(0);
    }
  }

  @media (max-width: 640px) {
    .settings,
    .checkbox-grid {
      grid-template-columns: minmax(0, 1fr);
    }

    .checkbox-grid {
      grid-column: auto;
    }
  }

  @media (prefers-color-scheme: dark) {
    :global(:root) {
      --canvas: #17191c;
      --surface: #202327;
      --surface-subtle: #282c31;
      --panel-border: #3d434c;
      --control-border: #6f7884;
      --text: #f3f5f7;
      --text-muted: #b6bec9;
      --accent: #0f6cbd;
      --accent-text: #60a5fa;
      --accent-soft: #163a59;
      --danger: #ff7a70;
      --danger-solid: #c42b1c;
      --danger-ring: rgb(255 122 112 / 30%);
      --success: #54b054;
      --error-bg: #44211f;
      --success-bg: #18351e;
      --focus: #60a5fa;
      --panel-shadow: 0 1px 2px rgb(0 0 0 / 35%);
      --picker-surface: var(--surface-subtle);
      --picker-shadow:
        0 14px 36px rgb(0 0 0 / 52%), 0 2px 10px rgb(0 0 0 / 36%);
      color-scheme: dark;
    }

    button.secondary {
      background: var(--surface-subtle);
    }

    button.secondary:hover:not(:disabled),
    button.secondary:active:not(:disabled) {
      border-color: var(--accent-text);
      color: var(--accent-text);
    }
  }

  @media (prefers-reduced-motion: reduce) {
    select,
    input,
    button {
      transition-duration: 0.01ms;
    }

    .dot {
      animation: none;
      opacity: 1;
    }

    .saved-row,
    .error {
      animation-duration: 0.01ms;
    }

    @supports (appearance: base-select) {
      select::picker-icon,
      ::picker(select),
      select option {
        transition: none;
      }
    }
  }
</style>
