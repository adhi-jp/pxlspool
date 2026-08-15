<script lang="ts">
  import { invoke } from "@tauri-apps/api/core";
  import { onMount } from "svelte";

  type MonitorInfo = {
    index: number;
    name: string;
    width: number;
    height: number;
  };

  let monitors = $state<MonitorInfo[]>([]);
  let selectedMonitorIndex = $state<number | undefined>(undefined);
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
    if (selectedMonitorIndex === undefined) {
      errorMessage = "Select a monitor to record";
      return;
    }

    busy = true;
    errorMessage = "";
    savedPath = "";

    try {
      await invoke("start_recording", { monitorIndex: selectedMonitorIndex });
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

  <button
    class:stop={recording}
    disabled={busy || (!recording && selectedMonitorIndex === undefined)}
    onclick={toggleRecording}
  >
    {busy ? "Processing…" : recording ? "Stop recording" : "Start recording"}
  </button>

  {#if recording}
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
