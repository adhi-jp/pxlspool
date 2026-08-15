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

  type CaptureFormat = "h264" | "lossless";

  let monitors = $state<MonitorInfo[]>([]);
  let windows = $state<WindowInfo[]>([]);
  let captureMode = $state<"monitor" | "window">("monitor");
  let selectedMonitorIndex = $state<number | undefined>(undefined);
  let selectedWindowHwnd = $state<number | undefined>(undefined);
  let withCursor = $state(true);
  let withAudio = $state(true);
  let format = $state<CaptureFormat>("h264");
  let recording = $state(false);
  let busy = $state(false);
  let elapsedSeconds = $state(0);
  let savedPath = $state("");
  let errorMessage = $state("");

  let recordingStartedAt = 0;
  let elapsedTimer: ReturnType<typeof setInterval> | undefined;
  let statusTimer: ReturnType<typeof setInterval> | undefined;
  let polling = false;

  onMount(() => {
    void initialize();
    return stopTimers;
  });

  async function initialize() {
    busy = true;
    errorMessage = "";

    try {
      monitors = await invoke<MonitorInfo[]>("list_monitors");
      selectedMonitorIndex = monitors[0]?.index;
      await loadWindows();
    } catch (error) {
      errorMessage = formatError(error);
    }

    try {
      if (await invoke<boolean>("is_recording")) {
        recording = true;
        startTimers();
      }
    } catch (error) {
      errorMessage = formatError(error);
    } finally {
      busy = false;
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
    let target: CaptureTarget;
    if (captureMode === "monitor") {
      if (selectedMonitorIndex === undefined) {
        errorMessage = "Select a monitor to record";
        return;
      }
      target = { kind: "monitor", monitor_index: selectedMonitorIndex };
    } else {
      if (selectedWindowHwnd === undefined) {
        errorMessage = "Select a window to record";
        return;
      }
      target = { kind: "window", hwnd: selectedWindowHwnd };
    }

    busy = true;
    errorMessage = "";
    savedPath = "";

    try {
      await invoke("start_recording", { target, withCursor, withAudio, format });
      recording = true;
      startTimers();
    } catch (error) {
      errorMessage = formatError(error);
    } finally {
      busy = false;
    }
  }

  async function stopRecording() {
    busy = true;
    errorMessage = "";
    stopTimers();

    try {
      savedPath = await invoke<string>("stop_recording");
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

  function targetIsSelected() {
    return captureMode === "monitor"
      ? selectedMonitorIndex !== undefined
      : selectedWindowHwnd !== undefined;
  }

  function startTimers() {
    stopTimers();
    recordingStartedAt = Date.now();
    elapsedSeconds = 0;
    elapsedTimer = setInterval(() => {
      elapsedSeconds = Math.floor((Date.now() - recordingStartedAt) / 1000);
    }, 250);
    statusTimer = setInterval(() => void pollRecordingState(), 1000);
  }

  function stopTimers() {
    if (elapsedTimer !== undefined) {
      clearInterval(elapsedTimer);
      elapsedTimer = undefined;
    }
    if (statusTimer !== undefined) {
      clearInterval(statusTimer);
      statusTimer = undefined;
    }
  }

  async function pollRecordingState() {
    if (polling || busy || !recording) return;
    polling = true;

    try {
      const active = await invoke<boolean>("is_recording");
      if (!active && recording && !busy) await stopRecording();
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

  <fieldset class="mode" disabled={busy || recording}>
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
  </fieldset>

  {#if captureMode === "monitor"}
    <label for="monitor">Monitor to record</label>
    <select
      id="monitor"
      bind:value={selectedMonitorIndex}
      disabled={busy || recording || monitors.length === 0}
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
    <div class="window-select">
      <select
        id="window"
        bind:value={selectedWindowHwnd}
        disabled={busy || recording || windows.length === 0}
      >
        {#if windows.length === 0}
          <option value={undefined}>No windows found</option>
        {:else}
          {#each windows as win (win.hwnd)}
            <option value={win.hwnd}>{win.title}</option>
          {/each}
        {/if}
      </select>
      <button type="button" disabled={busy || recording} onclick={refreshWindows}>
        Refresh
      </button>
    </div>
  {/if}

  <label class="checkbox">
    <input type="checkbox" bind:checked={withCursor} disabled={busy || recording} />
    Include cursor
  </label>

  <label class="checkbox">
    <input type="checkbox" bind:checked={withAudio} disabled={busy || recording} />
    Record system audio
  </label>

  <label for="format">Format</label>
  <select id="format" bind:value={format} disabled={busy || recording}>
    <option value="h264">H.264 (MP4)</option>
    <option value="lossless">Lossless (MKV)</option>
  </select>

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
    <p class="saved" aria-live="polite">Saved to: {savedPath}</p>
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
    width: min(32rem, calc(100% - 3rem));
    margin: 0 auto;
    padding-top: 12vh;
    display: grid;
    gap: 1rem;
  }

  h1 {
    margin: 0 0 1rem;
    text-align: center;
  }

  label {
    font-weight: 600;
  }

  .mode {
    margin: 0;
    padding: 0;
    border: 0;
  }

  .mode-options,
  .window-select,
  .checkbox {
    display: flex;
    align-items: center;
    gap: 0.75rem;
    /* Cancel the implicit min-width:auto of grid items so that even long window
       titles fit within the container width */
    min-width: 0;
  }

  .mode-options label,
  .checkbox {
    font-weight: 400;
  }

  .window-select select {
    min-width: 0;
    flex: 1;
  }

  select,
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

  button.stop {
    border-color: #dc2626;
    background: #dc2626;
  }

  button:disabled {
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

    select {
      color: #f3f4f6;
      background: #303136;
    }
  }
</style>
