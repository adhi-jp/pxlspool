<script lang="ts">
  import { Channel, invoke } from "@tauri-apps/api/core";
  import { onMount, tick, untrack } from "svelte";
  import Icon from "$lib/Icon.svelte";
  import TitleBar from "$lib/TitleBar.svelte";
  import { catalogs, resolveLocale, type LanguagePreference, type Locale } from "$lib/i18n";
  import { hasRecordingRecovery, localizeDiagnostic, savedVideoPath } from "$lib/i18n/diagnostics";
  import { blockReloadMenu, isReloadKey } from "$lib/reload";

  type MonitorInfo = {
    index: number;
    name: string;
    devicePath?: string;
    width: number;
    height: number;
    primary: boolean;
  };

  type WindowInfo = {
    hwnd: number;
    title: string;
  };

  // The region is in physical pixels, origin at the top-left of the monitor (width and height are even).
  type Region = {
    monitor_index: number;
    x: number;
    y: number;
    width: number;
    height: number;
  };

  type CaptureTarget =
    | { kind: "monitor"; monitor_index: number }
    | { kind: "window"; hwnd: number }
    | ({ kind: "region" } & Region);

  type TargetSelection = {
    target: CaptureTarget;
    expectedMonitor?: { name: string; devicePath: string };
  };

  type Codec = "h264" | "hevc" | "lossless";
  type Preset = "low" | "standard" | "high";
  const qualityOptions = ["low", "standard", "high", "custom"] as const;
  type CaptureMode = CaptureTarget["kind"];

  // Mirror Codec::bitrate in settings.rs, in kbps.
  const presetBitratesKbps = {
    h264: { low: 8000, standard: 15000, high: 30000 },
    hevc: { low: 5000, standard: 10000, high: 20000 },
  };

  type AppSettings = {
    codec: Codec;
    preset: Preset;
    video_bitrate_kbps?: number;
    fps: number;
    save_dir: string;
    with_audio: boolean;
    with_input_log: boolean;
    with_cursor: boolean;
    minimize_on_start: boolean;
    start_countdown: boolean;
    minimize_to_tray: boolean;
    hotkey_enabled: boolean;
    hotkey: string;
    auto_update: boolean;
    language: LanguagePreference;
  };

  type RecordingTargets = Pick<AppSettings,
    "codec" | "fps" | "with_audio" | "with_cursor" | "with_input_log"
  > & { video_bitrate_kbps: number | null; audio_bitrate_kbps: number | null };

  type HotkeyStatus = Pick<AppSettings, "hotkey" | "hotkey_enabled"> & {
    registered: boolean;
    // Windows only: the character that the keyboard layout gives the key.
    key_label?: string | null;
  };

  type RecordingStatus = {
    elapsed_ms: number;
    session_serial: number;
    failure_serial: number;
    failed_confirmation: number | null;
    confirmation_error: string | null;
    from_cli: boolean;
    settings: RecordingTargets | null;
    recording: boolean;
    finalizing?: boolean;
    saved_path: string | null;
    error: string | null;
    saved_by_hotkey: boolean;
    stopped_by_time_limit: boolean;
    warning: string | null;
  };

  type RecordingRevision = Pick<RecordingStatus, "session_serial" | "failure_serial" | "failed_confirmation">;

  type UpdateStatus = { state: "ready" | "available"; version: string };

  let monitors = $state<MonitorInfo[]>([]);
  let windows = $state<WindowInfo[]>([]);
  let captureMode = $state<CaptureMode>("monitor");
  const linux = typeof navigator !== "undefined" && navigator.platform.startsWith("Linux");
  let windowOnly = $state(false);
  // null keeps a lost selection distinct from an initially empty list.
  let selectedMonitor = $state.raw<MonitorInfo | null | undefined>(undefined);
  let selectedMonitorIndex = $derived(selectedMonitor === null ? null : selectedMonitor?.index);
  let selectedWindowHwnd = $state<number | null | undefined>(undefined);
  let selectedRegion = $state<Region | null>(null);
  let selectingRegion = $state(false);
  let regionButton = $state<HTMLButtonElement>();
  // Use the region only if it belongs to the selected monitor (switching monitors makes it look unselected).
  let currentRegion = $derived(
    selectedRegion?.monitor_index === selectedMonitorIndex ? selectedRegion : null,
  );
  let settings = $state<AppSettings>({
    codec: "h264",
    preset: "standard",
    fps: 60,
    save_dir: "",
    with_audio: true,
    with_input_log: false,
    with_cursor: true,
    minimize_on_start: true,
    start_countdown: false,
    minimize_to_tray: false,
    hotkey_enabled: true,
    hotkey: "Ctrl+Shift+F9",
    auto_update: true,
    language: "system",
  });
  let systemLocale = $state<Locale>("en");
  let languageReady = $state(false);
  let locale = $derived(resolveLocale(settings.language, systemLocale));
  let messages = $derived(catalogs[locale]);
  let languagePreference = $derived(settings.language ?? "system");
  let languageOptions = $derived<Record<LanguagePreference, { label: string; lang?: Locale }>>({
    system: { label: messages.systemLanguage },
    en: { label: catalogs.en.languageName, lang: "en" },
    ja: { label: catalogs.ja.languageName, lang: "ja" },
  });
  let codecLabels = $derived({
    h264: `${messages.codecLabels.h264} (MP4)`,
    hevc: `${messages.codecLabels.hevc} (MP4)`,
    lossless: `${messages.codecLabels.lossless} (MKV)`,
  });
  let monitorSelectLabel = $derived.by(() => {
    // Before the first answers, an empty list says nothing.
    if (monitors.length === 0) return initialized ? messages.noMonitors : "";
    const monitor = monitors.find(({ index }) => index === selectedMonitorIndex);
    return monitor ? messages.monitorOption(monitor) : messages.selectTarget.monitor;
  });
  let windowSelectLabel = $derived.by(() => {
    if (windows.length === 0) return initialized ? messages.noWindows : "";
    return windows.find(({ hwnd }) => hwnd === selectedWindowHwnd)?.title ?? messages.selectTarget.window;
  });
  let saveDirDraft = $state("");
  let saveDirInput = $state<HTMLInputElement>();
  let bitrateDraft = $state("");
  let bitrateError = $state(false);
  let bitrateInput = $state<HTMLInputElement>();
  let bitrateErrorRow = $state<HTMLElement>();
  let hotkeyHint = $state<HTMLElement>();
  let draftKbps = $derived(Number(bitrateDraft));
  let validBitrate = $derived(Number.isInteger(draftKbps) && draftKbps >= 500 && draftKbps <= 200000);
  let customBitrate = $derived(settings.video_bitrate_kbps !== undefined);
  let qualityPreset = $derived<Preset | "custom">(customBitrate ? "custom" : settings.preset);
  let settingsLoaded = $state(false);
  let initialized = $state(false);
  let recording = $state(false);
  // The CLI can record another target than the one shown.
  let fromCli = $state(false);
  let recordingBusy = $state(false);
  let recordingFinalizing = $state(false);
  let otherBusy = $state(false);
  let busy = $derived(recordingBusy || otherBusy);
  let recordingControlBusy = $derived(recordingBusy || recordingFinalizing || (!recording && otherBusy));
  let settingsDisabled = $derived(busy || recording || !settingsLoaded);
  let countdown = $state(0);
  let targetsLocked = $derived(busy || recording || selectingRegion || countdown > 0);
  let countdownTimer: ReturnType<typeof setInterval> | undefined;
  let elapsedSeconds = $state(0);
  let savedPath = $state("");
  let savedByHotkey = $state(false);
  let savedByTimeLimit = $state(false);
  let errorMessage = $state<string | { selectTarget: CaptureMode }>("");
  // A status poll cannot tell whether either target list has recovered.
  const listErrors = $state<{ monitors?: string; windows?: string }>({});
  let usesMonitorList = $derived(captureMode !== "window" || windowOnly);
  let completionError = $state("");
  let revealError = $state("");
  let recordingStatusError = $state("");
  let failureAnnouncement = $state(0);
  let warningMessage = $state("");
  let update = $state.raw<UpdateStatus | null>(null);
  let updateMessage = $derived(update ? messages.updateStatus[update.state](update.version) : "");
  // Separate from errorMessage so that neither hides the other.
  let updateOpen = $state(false);
  let updateTrigger = $state<HTMLButtonElement>();
  let updateError = $state("");
  let displayedUpdateError = $derived(localizeDiagnostic(updateError, locale));
  let updateErrorRow = $state<HTMLElement>();
  let resultArea = $state<HTMLElement>();
  let settingsError = $state<string | { saveError: string; reloadError: string }>("");
  // Separate from settingsError so that saving another setting does not hide it.
  let hotkeyError = $state("");
  let hotkeyTargetError = $state<string | null>(null);
  // null means unregistered. A missing IPC status leaves registration unknown.
  let registeredHotkey = $state<string | null | undefined>(null);
  // A queued registration retry can still report the old setting during a save.
  let pendingHotkeyEnabled = $state<boolean>();
  let displayedError = $derived(
    typeof errorMessage === "string"
      ? localizeDiagnostic(errorMessage, locale)
      : messages.selectTarget[errorMessage.selectTarget],
  );
  let displayedTargetListError = $derived(localizeDiagnostic(
    (captureMode === "window" ? listErrors.windows : undefined) ?? (usesMonitorList ? listErrors.monitors : undefined) ?? "",
    locale,
  ));
  let displayedCompletionError = $derived(localizeDiagnostic(completionError, locale));
  let displayedRevealError = $derived(localizeDiagnostic(revealError, locale));
  let displayedRecordingStatusError = $derived(localizeDiagnostic(recordingStatusError, locale));
  let errorVideoPath = $derived(savedVideoPath(completionError));
  let displayedWarning = $derived(localizeDiagnostic(warningMessage, locale));
  let displayedHotkeyError = $derived(
    hotkeyError === (typeof settingsError === "string" ? settingsError : settingsError.saveError)
      ? ""
      : localizeDiagnostic(hotkeyError, locale),
  );
  let displayedSettingsError = $derived(
    typeof settingsError === "string"
      ? localizeDiagnostic(settingsError, locale)
      : messages.settingsRecovery(
          localizeDiagnostic(settingsError.saveError, locale),
          localizeDiagnostic(settingsError.reloadError, locale),
        ),
  );
  let showSettingsSaveErrorOnMain = $state(false);
  let displayedMainSettingsError = $derived(
    !settingsLoaded || showSettingsSaveErrorOnMain ? displayedSettingsError : "",
  );

  // The page being shown. The app always starts on the main page at launch.
  let page = $state<"main" | "settings">("main");
  let settingsButton = $state<HTMLButtonElement>();
  let recordButton = $state<HTMLButtonElement>();
  let refreshButton = $state<HTMLButtonElement>();
  let settingsHeading = $state<HTMLHeadingElement>();
  let backButton = $state<HTMLButtonElement>();
  let settingsPage = $state<HTMLElement>();
  let contentArea = $state<HTMLElement>();

  const defaultHotkey = "Ctrl+Shift+F9";
  // starting: waiting until the backend has finished stopping the current hotkey.
  let hotkeyCapture = $state<"idle" | "starting" | "capturing" | "applying">("idle");
  let hotkeyRuleError = $state<"" | "invalidHotkey" | "hotkeyModifierRule">("");
  let hotkeyButton = $state<HTMLButtonElement>();
  // On Linux a captured hotkey waits here until its key is released.
  let pendingHotkey: { hotkey: string; code: string } | null = null;
  // Have the backend process capture start, end, and apply in the order they were issued.
  let hotkeyQueue: Promise<unknown> = Promise.resolve();
  // A number for ignoring a stale start result that arrives after a cancel.
  let hotkeyAttempt = 0;
  // KeyboardEvent.code key names that global-hotkey accepts (compared in uppercase).
  const functionKey = /^F([1-9]|1[0-9]|2[0-4])$/;
  const typingKey = /^(KEY[A-Z]|DIGIT[0-9]|NUMPAD[0-9])$/;
  const keysNeedingModifier = new Set([
    "BACKQUOTE",
    "BACKSLASH",
    "BRACKETLEFT",
    "BRACKETRIGHT",
    "COMMA",
    "EQUAL",
    "MINUS",
    "PERIOD",
    "QUOTE",
    "SEMICOLON",
    "SLASH",
    "CAPSLOCK",
    "ENTER",
    "SPACE",
    "TAB",
    "NUMLOCK",
    "NUMPADADD",
    "NUMPADDECIMAL",
    "NUMPADDIVIDE",
    "NUMPADENTER",
    "NUMPADEQUAL",
    "NUMPADMULTIPLY",
    "NUMPADSUBTRACT",
    "ESCAPE",
  ]);
  const standaloneKeys = new Set([
    "BACKSPACE",
    "DELETE",
    "END",
    "HOME",
    "INSERT",
    "PAGEDOWN",
    "PAGEUP",
    "PAUSE",
    "PRINTSCREEN",
    "SCROLLLOCK",
    "ARROWDOWN",
    "ARROWLEFT",
    "ARROWRIGHT",
    "ARROWUP",
    "AUDIOVOLUMEDOWN",
    "AUDIOVOLUMEUP",
    "AUDIOVOLUMEMUTE",
    "MEDIAPLAY",
    "MEDIAPAUSE",
    "MEDIAPLAYPAUSE",
    "MEDIASTOP",
    "MEDIATRACKNEXT",
    "MEDIATRACKPREVIOUS",
  ]);
  let hotkeyKeyLabel = $state<string | null>();
  let hotkeyDisplay = $derived(formatHotkey(settings.hotkey, hotkeyKeyLabel));
  let hotkeyEnabled = $derived(initialized && pendingHotkeyEnabled === undefined && settings.hotkey_enabled);
  let hotkeyWorks = $derived(hotkeyEnabled && registeredHotkey === settings.hotkey);
  let displayedHotkeyTargetError = $derived(
    hotkeyWorks && !countdown && !recording && hotkeyTargetError !== null
      ? [messages.retryHotkeyTarget, localizeDiagnostic(hotkeyTargetError, locale)].filter(Boolean).join(" ")
      : "",
  );
  let savedPrefix = $derived(
    savedByTimeLimit
      ? messages.savedByTimeLimit
      : savedByHotkey
        ? messages.savedByHotkey
        : messages.saved,
  );
  // Announce only the recording outcome, in one region that the page switch does not recreate.
  // The elapsed time is not included. Errors are handled by role="alert".
  let announcement = $derived(
    [
      recordingFinalizing ? messages.processing
        : countdown ? messages.countingDown(countdown)
        : recording ? messages.recording
        : savedPath && !completionError ? `${savedPrefix} ${savedPath}` : "",
      displayedWarning,
    ]
      .filter(Boolean)
      .join(" "),
  );

  // CLI overrides belong to the current session only.
  let sessionSettings = $state.raw<RecordingTargets | null>(null);
  let settingsSummary = $derived.by(() => {
    const current = sessionSettings ?? settings;
    const quality = current.codec === "lossless"
      ? messages.noQualityLoss
      : current.video_bitrate_kbps != null
        ? `${current.video_bitrate_kbps} kbps`
        : messages.presetLabels[settings.preset];
    return [
      messages.codecLabels[current.codec],
      quality,
      `${current.fps}fps`,
      sessionSettings?.audio_bitrate_kbps != null
        ? `${messages.audioOn} (${sessionSettings.audio_bitrate_kbps} kbps)`
        : current.with_audio ? messages.audioOn : messages.audioOff,
      ...(!current.with_cursor ? [messages.cursorOff] : []),
      ...(current.with_input_log ? [messages.inputLogSummary] : []),
    ].join(" · ");
  });

  // Older parsers discard buttons inside selects, breaking Svelte's anchor resolution.
  // Insert the button only when the browser supports base-select.
  const supportsBaseSelect = CSS.supports("appearance", "base-select");

  function frameRateLabel(fps: number) {
    return `${fps} fps`;
  }

  let recordingStartedAt = 0;
  let disposed = false;
  let elapsedTimer: ReturnType<typeof setInterval> | undefined;
  let statusTimer: ReturnType<typeof setInterval> | undefined;
  let polling = false;
  let pollingUpdate = false;
  // The checkbox changes before the save completes. Poll using the last saved setting.
  let updatesEnabled = false;
  let updateOperation = 0;
  let pendingReleasePage: number | undefined;
  let recordingOperation = $state(0);
  let revealingOperation = $state<number>();
  let sessionSerial = 0;
  let lastSavedSessionSerial: number | undefined;
  // A number for ignoring a window list that a newer request has replaced.
  let windowRequest = 0;
  let postRecordingReload: "pending" | "loading" | undefined;
  let hotkeySelection = $derived(selectedTarget() ??
    (linux ? { target: null } : { target: null, expectedMonitor: null }));
  let readyHotkey = $state.raw<typeof hotkeySelection>();
  let hotkeyRevision = 0;
  let hotkeyWrite = 0;
  let hotkeyWriteTimer: ReturnType<typeof setTimeout> | undefined;
  const inputWaits = new Set<() => void>();
  // The backend retains recording failures across polls. The visible alert can
  // already belong to a newer action, such as a failed region selection.
  let lastStatusError: string | null = null;
  let lastFailureSerial = $state(0);
  let lastFailedConfirmation: number | null = null;
  let acknowledgedFailureSerial: number | undefined;
  let enterDown = false;

  onMount(() => {
    startStatusPolling();
    void initialize();
    return () => {
      disposed = true;
      stopTimers();
    };
  });

  $effect(() => {
    document.documentElement.lang = locale;
  });

  $effect(() => {
    if (!initialized) return;
    const selection = hotkeySelection;
    untrack(() => void publishHotkeyTarget(selection));
  });

  // Show a new result or error in a small window, unless the focus is on another control.
  // showUpdateFailure does this for update errors.
  let shownResults: string[] = [];
  $effect(() => {
    // The same failure can happen again.
    const failure = (text: string, serial: number) => text && `${serial} ${text}`;
    // The order of the rows in resultArea.
    const results = [
      failure(displayedCompletionError, lastFailureSerial) || savedPath, displayedWarning,
      failure(displayedError, failureAnnouncement), displayedHotkeyTargetError,
      displayedTargetListError, displayedMainSettingsError, displayedRevealError, displayedRecordingStatusError,
    ];
    const changed = results.findIndex((result, index) => result && result !== shownResults[index]);
    shownResults = results;
    const active = document.activeElement;
    if (changed < 0 || (active && active !== document.body && active !== untrack(() => recordButton))) return;
    const row = results.slice(0, changed).filter(Boolean).length;
    // The rows are bound only after this effect.
    void tick().then(() => resultArea?.children[row]?.scrollIntoView({ block: "nearest" }));
  });

  // When the page is destroyed, restore the hotkey if a capture is in progress.
  onMount(() => () => {
    if (hotkeyCapture === "starting" || hotkeyCapture === "capturing") {
      void queueHotkey(() => invoke("end_hotkey_capture")).catch(() => {});
    }
  });

  // An open picker also closes on content scrolling, scrollbar use, window resizing, or
  // deactivation (selecting, clicking outside, and Esc close it by browser default).
  onMount(() => {
    const content = contentArea;
    if (!supportsBaseSelect || !content) return;
    const close = () => void closeOpenPickers();
    const closeOnContentPress = (event: MouseEvent) => {
      if (event.target === content) close();
    };
    content.addEventListener("scroll", close, { passive: true });
    content.addEventListener("mousedown", closeOnContentPress);
    window.addEventListener("resize", close);
    window.addEventListener("blur", close);
    return () => {
      content.removeEventListener("scroll", close);
      content.removeEventListener("mousedown", closeOnContentPress);
      window.removeEventListener("resize", close);
      window.removeEventListener("blur", close);
    };
  });

  // Cancel the capture when the settings controls can no longer be used.
  $effect(() => {
    const active = hotkeyCapture === "starting" || hotkeyCapture === "capturing";
    if ((busy || recording || !settingsLoaded) && active) {
      untrack(() => void cancelHotkeyCapture());
    }
  });

  async function initialize() {
    otherBusy = true;
    errorMessage = "";
    const initialStatus = pollRecordingState();
    const localeRequest = invoke<Locale>("system_locale").catch(() => "en");

    try {
      replaceSettings(await invoke<AppSettings>("get_settings"), true);
      saveDirDraft = settings.save_dir;
      settingsLoaded = true;
    } catch (error) {
      settingsError = formatError(error);
    }
    systemLocale = resolveLocale(await localeRequest);
    languageReady = true;
    setUpdatesEnabled(settingsLoaded && settings.auto_update);

    // Clear any capture state left over from before the reload.
    await restoreHotkey();

    await loadTargetLists(true);
    await initialStatus;
    if (disposed) return;
    // Retry a lost status once without delaying the window or retrying a real conflict.
    if (registeredHotkey === undefined) void restoreHotkey();
    otherBusy = false;
    initialized = true;
  }

  function cancelCountdown() {
    clearInterval(countdownTimer);
    countdownTimer = undefined;
    countdown = 0;
  }

  function beginCountdown() {
    const deadline = performance.now() + 3000;
    countdown = 3;
    const timer = setInterval(() => {
      if (timer !== countdownTimer) return;
      const remaining = deadline - performance.now();
      if (remaining > 0) {
        countdown = Math.ceil(remaining / 1000);
        return;
      }
      clearInterval(timer);
      countdown = 1;
      void finishCountdown(timer);
    }, 100);
    countdownTimer = timer;
  }

  // Another recording can start and end between two polls, so check before starting.
  // The countdown stays cancellable until the status arrives.
  async function finishCountdown(timer: typeof countdownTimer) {
    // Drop the answer of a poll sent before this check.
    recordingOperation++;
    let status: RecordingStatus;
    try {
      status = await invoke<RecordingStatus>("recording_status");
    } catch (error) {
      if (timer !== countdownTimer) return;
      cancelCountdown();
      errorMessage = `Could not start recording: ${formatError(error)}`;
      return;
    }
    if (timer !== countdownTimer) return;
    applyRecordingStatus(status);
    if (timer !== countdownTimer) return;
    cancelCountdown();
    await startRecording({
      session_serial: status.session_serial,
      failure_serial: status.failure_serial,
      failed_confirmation: status.failed_confirmation,
    });
  }

  // A poll may change Stop into Start, or replace the recording under a held button.
  function captureRecordPress() {
    const operation = recordingOperation;
    const timer = countdownTimer;
    // The final status check changes the operation but still allows Cancel.
    return () => timer === countdownTimer && (timer !== undefined || operation === recordingOperation);
  }
  let pointerPress: (() => boolean) | undefined;
  let spacePress: (() => boolean) | undefined;

  async function toggleRecording() {
    if (recordingControlBusy || (selectingRegion && !recording)) return;
    if (countdown) {
      cancelCountdown();
    } else if (recording) {
      await stopRecording();
    } else if (settings.start_countdown) {
      beginCountdown();
    } else {
      await startRecording();
    }
  }

  // Return focus that was lost to disabling during processing to the button that was used.
  // Return it only if that button had focus when used and focus is still lost now.
  function focusedOrNull(button: HTMLElement | undefined) {
    return button && document.activeElement === button ? button : null;
  }

  async function restoreFocus(
    target: () => HTMLElement | undefined,
    returnFocus: Element | null,
  ) {
    if (!returnFocus) return;
    await tick();
    const active = document.activeElement;
    const focusLost = !active || active === document.body || active === returnFocus;
    const element = focusLost ? target() : undefined;
    element?.focus();
    return element;
  }

  async function restoreOtherOperationFocus(
    target: () => HTMLElement | undefined,
    returnFocus: Element | null,
  ) {
    if (recordingBusy || countdown) return;
    return restoreFocus(() => {
      if (recordingBusy || countdown) return;
      const element = target();
      if (recording && element === recordButton) return settingsButton;
      return element?.isConnected && !element.matches(":disabled") ? element : settingsButton;
    }, returnFocus);
  }

  async function startRecording(expected?: RecordingRevision) {
    recordingOperation++;
    const selection = selectedTarget();
    if (selection === undefined) {
      errorMessage = { selectTarget: captureMode };
      return;
    }

    let returnFocus = focusedOrNull(recordButton);
    recordingBusy = true;
    errorMessage = "";
    clearCurrentListErrors();
    updateError = "";
    completionError = "";
    revealError = "";
    savedPath = "";
    savedByHotkey = false;
    savedByTimeLimit = false;

    try {
      const status = await invoke<RecordingStatus>("start_recording", { ...selection, expected });
      if (applyRecordingStatus(status)) returnFocus = null;
    } catch (error) {
      errorMessage = formatError(error);
      if (showRecordingResult()) returnFocus = null;
    } finally {
      recordingBusy = false;
    }
    await restoreFocus(() => recordButton, returnFocus);
  }

  async function stopRecording() {
    recordingOperation++;
    let returnFocus = focusedOrNull(recordButton);
    recordingBusy = true;
    errorMessage = "";
    stopElapsedTimer();

    try {
      const status = await invoke<RecordingStatus>("stop_recording", { sessionSerial });
      if (applyRecordingStatus(status)) returnFocus = null;
    } catch (error) {
      errorMessage = formatError(error);
      if (showRecordingResult()) returnFocus = null;
    } finally {
      recordingBusy = false;
    }
    await restoreFocus(() => recordButton?.disabled ? settingsButton : recordButton, returnFocus);
  }

  async function refreshTargets() {
    const returnFocus = document.activeElement;
    const previous = hotkeySelection;
    const fromButton = returnFocus === refreshButton;
    otherBusy = true;
    errorMessage = "";
    clearCurrentListErrors();

    try {
      if (registeredHotkey === undefined && hotkeyCapture === "idle") void restoreHotkey();
      await loadTargetLists(false);
      // Renew the channel and redraw the region guide even if a previous
      // reply was lost. A changed selection already triggers the effect.
      if (!disposed && hotkeySelection === previous) {
        void publishHotkeyTarget(hotkeySelection);
      }
    } finally {
      otherBusy = false;
    }
    // The refresh can replace its button. The keyboard shortcut can leave the focus anywhere.
    await restoreOtherOperationFocus(
      () => fromButton ? refreshButton : returnFocus instanceof HTMLElement ? returnFocus : undefined,
      returnFocus,
    );
  }

  function clearCurrentListErrors() {
    if (usesMonitorList) delete listErrors.monitors;
    if (captureMode === "window") delete listErrors.windows;
  }

  async function loadTargetLists(initial: boolean) {
    const errors: typeof listErrors = {};
    // A window-only session shows no monitor controls, so look for monitors here too.
    if (initial || usesMonitorList) {
      try {
        await loadMonitors();
      } catch (error) {
        errors.monitors = formatError(error);
      }
    }
    // A successful monitor query can switch this refresh to window-only mode.
    if (initial || captureMode === "window") {
      try {
        await loadWindows();
      } catch (error) {
        errors.windows = formatError(error);
      }
    }
    Object.assign(listErrors, errors);
  }

  async function loadMonitors() {
    const previous = monitors;
    monitors = await invoke<MonitorInfo[]>("list_monitors");
    // Windows can give another monitor the same display number or friendly name.
    const kept = monitors.filter((monitor) =>
      previous.some(({ index, name, devicePath }) => index === monitor.index &&
        name === monitor.name && (devicePath ?? "") === (monitor.devicePath ?? "")));
    if (selectedMonitor === undefined) {
      selectedMonitor = monitors.find((monitor) => monitor.primary) ?? monitors[0];
    } else if (selectedMonitor) {
      const refreshed = kept.find((monitor) => monitor.index === selectedMonitorIndex);
      if (!refreshed) selectedMonitor = null;
    }
    const region = selectedRegion;
    if (region && !kept.some((monitor) =>
      monitor.index === region.monitor_index &&
      region.x + region.width <= monitor.width &&
      region.y + region.height <= monitor.height
    )) {
      selectedRegion = null;
    }
    // Linux returns an empty list when only X11 windows can be recorded.
    windowOnly = linux && monitors.length === 0;
    if (windowOnly) captureMode = "window";
  }

  function selectMonitor(index: number | null | undefined) {
    selectedMonitor = index == null ? index : monitors.find((monitor) => monitor.index === index) ?? null;
  }

  function monitorExpectation({ name, devicePath }: MonitorInfo): Pick<TargetSelection, "expectedMonitor"> {
    return linux ? {} : { expectedMonitor: { name, devicePath: devicePath ?? "" } };
  }

  async function loadWindows() {
    postRecordingReload = undefined;
    windowRequest++;
    showWindows(await invoke<WindowInfo[]>("list_windows"));
  }

  // Windows come and go while the page is open. Unlike the refresh button, this neither locks
  // the controls nor reports an error, and it leaves an open list alone.
  async function reloadWindows() {
    const blocked = () => disposed || targetsLocked || openPickers().length > 0;
    if (blocked()) return;
    if (postRecordingReload) postRecordingReload = "loading";
    const request = ++windowRequest;
    try {
      const nextWindows = await invoke<WindowInfo[]>("list_windows");
      if (request !== windowRequest) return;
      if (blocked()) {
        if (postRecordingReload) postRecordingReload = "pending";
        return;
      }
      postRecordingReload = undefined;
      showWindows(nextWindows);
    } catch {
      if (request === windowRequest) postRecordingReload = undefined;
      // The refresh button reports it.
    }
  }

  function showWindows(nextWindows: WindowInfo[]) {
    delete listErrors.windows;
    windows = nextWindows;
    if (selectedWindowHwnd === undefined) {
      selectedWindowHwnd = windows[0]?.hwnd;
    } else if (!windows.some((win) => win.hwnd === selectedWindowHwnd)) {
      selectedWindowHwnd = null;
    }
  }

  // Wait until the selection overlay closes. On cancel (null), keep the previous region.
  async function selectRegion() {
    const monitor = selectedMonitor;
    if (!monitor) return;
    const returnFocus = focusedOrNull(regionButton);
    selectingRegion = true;
    errorMessage = "";
    try {
      const region = await invoke<Region | null>("select_region", {
        monitorIndex: monitor.index,
        initialRegion: currentRegion,
        ...monitorExpectation(monitor),
      });
      if (region) selectedRegion = region;
    } catch (error) {
      errorMessage = formatError(error);
    } finally {
      selectingRegion = false;
    }
    await restoreFocus(() => regionButton, returnFocus);
  }

  function selectedTarget(): TargetSelection | undefined {
    if (captureMode === "window") {
      return selectedWindowHwnd == null
        ? undefined
        : { target: { kind: "window", hwnd: selectedWindowHwnd } };
    }
    const monitor = selectedMonitor;
    if (!monitor) return;
    const target: CaptureTarget | undefined = captureMode === "monitor"
      ? { kind: "monitor", monitor_index: monitor.index }
      : currentRegion ? { kind: "region", ...currentRegion } : undefined;
    return target && { target, ...monitorExpectation(monitor) };
  }

  function targetIsSelected() {
    return selectedTarget() !== undefined;
  }

  const targetControls = ".target .segment, .target select, .region-button";

  function interactingWithTarget() {
    return document.querySelector(`:is(${targetControls}):active`) ||
      openPickers().some((picker) => picker.closest(".target"));
  }

  // A native message can overtake a queued click. Wait for that input to
  // render, but switch to the next task if minimizing suspends rendering.
  function waitForTargetInput() {
    return new Promise<boolean>((resolve) => {
      let frame = requestAnimationFrame(() => { frame = requestAnimationFrame(finish); });
      let timer: ReturnType<typeof setTimeout> | undefined;
      // Minimizing can clear :active before the click that changes the target.
      let changingTarget = false;
      function pointerDown(event: PointerEvent) {
        if (event.target instanceof Element && event.target.closest(targetControls)) changingTarget = true;
      }
      function background() {
        if (timer === undefined && (document.hidden || !document.hasFocus())) timer = setTimeout(finish, 0);
      }
      function finish() {
        cancelAnimationFrame(frame);
        clearTimeout(timer);
        document.removeEventListener("visibilitychange", background);
        window.removeEventListener("blur", background);
        document.removeEventListener("pointerdown", pointerDown, true);
        inputWaits.delete(finish);
        resolve(!changingTarget);
      }
      inputWaits.add(finish);
      document.addEventListener("pointerdown", pointerDown, true);
      document.addEventListener("visibilitychange", background);
      window.addEventListener("blur", background);
    });
  }

  async function confirmHotkeyStart(selection: typeof hotkeySelection, request: number, write: number, published: boolean) {
    // Rust verifies the actual registration at press and start. A lost status
    // reply must not prevent us from confirming the displayed target.
    const current = () => published && !disposed && !selectingRegion && hotkeyCapture === "idle" &&
      hotkeyEnabled && (registeredHotkey === undefined || registeredHotkey === settings.hotkey) &&
      readyHotkey === selection && selection === hotkeySelection;
    let accepted = current() && !interactingWithTarget();
    if (accepted && !document.hidden && document.hasFocus()) {
      accepted = await waitForTargetInput() && current() && !interactingWithTarget();
    }
    try {
      // Explicitly decline a canceled press so it doesn't look like a stalled UI.
      await invoke("confirm_hotkey_start", { request, accepted });
    } catch (error) {
      if (accepted && current() && write === hotkeyWrite) {
        readyHotkey = undefined;
        hotkeyTargetError = formatError(error);
      }
    }
  }

  async function publishHotkeyTarget(selection: typeof hotkeySelection) {
    // Each real selection change creates a new object, even A -> B -> A.
    const refresh = readyHotkey === selection;
    if (!refresh) readyHotkey = undefined;
    const write = ++hotkeyWrite;
    const current = () => !disposed && write === hotkeyWrite && selection === hotkeySelection;
    clearTimeout(hotkeyWriteTimer);
    hotkeyWriteTimer = setTimeout(() => {
      if (!current()) return;
      hotkeyWrite++;
      readyHotkey = undefined;
      hotkeyTargetError = "Hotkey target update timed out";
    }, 2000);
    try {
      // A lost reply can leave Rust one revision ahead. Only the latest
      // selection may retry, and each channel is passed to Rust just once.
      while (current()) {
        let accepted = refresh;
        const onStart = new Channel<number>((request) => confirmHotkeyStart(selection, request, write, accepted));
        const reply = await invoke<{ revision: number; applied: boolean }>("set_hotkey_target",
          { ...selection, onStart, revision: hotkeyRevision, refresh });
        if (!current()) return;
        hotkeyRevision = reply.revision;
        if (!reply.applied) continue;
        accepted = true;
        hotkeyTargetError = null;
        if (selection.target) readyHotkey = selection;
        return;
      }
    } catch (error) {
      if (current()) {
        readyHotkey = undefined;
        hotkeyTargetError = formatError(error);
      }
    } finally {
      if (write === hotkeyWrite) clearTimeout(hotkeyWriteTimer);
    }
  }

  function replaceSettings(next: AppSettings, resetBitrate = false) {
    if (resetBitrate || next.video_bitrate_kbps !== settings.video_bitrate_kbps) {
      bitrateDraft = next.video_bitrate_kbps?.toString() ?? "";
      bitrateError = false;
    }
    settings = next;
  }

  async function changeSetting<K extends keyof AppSettings>(
    key: K,
    value: AppSettings[K],
  ) {
    await persistSettings({ ...settings, [key]: value }, key);
  }

  async function changeQuality(quality: Preset | "custom") {
    if (settingsDisabled || settings.codec === "lossless") return;
    const next = { ...settings };
    if (quality === "custom") {
      next.video_bitrate_kbps = presetBitratesKbps[settings.codec][settings.preset];
    } else {
      next.preset = quality;
      delete next.video_bitrate_kbps;
    }
    await persistSettings(next);
  }

  function editBitrate(value: string) {
    // Keep the text as entered. A number input's bind:value would coerce it to a number.
    bitrateDraft = value;
    if (validBitrate) bitrateError = false;
  }

  async function submitBitrate(event: SubmitEvent) {
    event.preventDefault();
    if (settingsDisabled || settings.codec === "lossless") return;
    if (!validBitrate) {
      bitrateError = true;
      bitrateInput?.focus();
      await tick();
      bitrateErrorRow?.scrollIntoView({ block: "nearest" });
      return;
    }
    if (draftKbps !== settings.video_bitrate_kbps) {
      void changeSetting("video_bitrate_kbps", draftKbps);
    }
  }

  function submitSaveDir(event: SubmitEvent) {
    event.preventDefault();
    void applySaveDir();
  }

  async function applySaveDir() {
    // "Copy as path" in Windows Explorer puts the path in quotes.
    saveDirDraft = saveDirDraft.replace(/^"(.*)"$/, "$1");
    await persistSettings({ ...settings, save_dir: saveDirDraft }, "save_dir");
  }

  async function persistSettings(next: AppSettings, changed?: keyof AppSettings) {
    const changingLanguage = changed === "language";
    // A failed save should not discard unrelated edits. A refused bitrate
    // itself is restored by the value change in replaceSettings.
    const resetBitrate = !changingLanguage && changed !== "save_dir" && !validBitrate;
    const previous = settings;
    const switchingHotkey = next.hotkey_enabled !== previous.hotkey_enabled;
    if (switchingHotkey) pendingHotkeyEnabled = next.hotkey_enabled;
    replaceSettings(next);
    const returnFocus = document.activeElement instanceof HTMLElement
      ? document.activeElement
      : undefined;
    let focusTarget = returnFocus;
    otherBusy = true;
    settingsError = "";

    try {
      const status = await queueHotkey(() =>
        invoke<HotkeyStatus>("update_settings", { settings: { ...next } }),
      );
      applyHotkeyStatus(status);
      setUpdatesEnabled(next.auto_update);
      if (switchingHotkey) hotkeyError = "";
    } catch (error) {
      const saveError = formatError(error);
      settingsError = saveError;
      showSettingsSaveErrorOnMain = page === "main";
      if (changed === "save_dir") focusTarget = saveDirInput;
      // Do not carry a refused change into a later save if reload also fails.
      replaceSettings(previous, resetBitrate);
      const status = hotkeyStatusFromError(error);
      if (status) applyHotkeyStatus(status);
      else if (switchingHotkey) registeredHotkey = undefined;
      if (switchingHotkey && status?.hotkey_enabled) hotkeyError = status.registered ? "" : saveError;
      try {
        const savedSettings = await invoke<AppSettings>("get_settings");
        if (!changingLanguage) {
          if (saveDirDraft === previous.save_dir) saveDirDraft = savedSettings.save_dir;
          replaceSettings(savedSettings, resetBitrate);
        } else {
          replaceSettings({ ...savedSettings, language: previous.language });
        }
        setUpdatesEnabled(savedSettings.auto_update);
      } catch (reloadError) {
        settingsError = { saveError, reloadError: formatError(reloadError) };
      }
    } finally {
      if (switchingHotkey) pendingHotkeyEnabled = undefined;
      otherBusy = false;
    }
    await tick();
    const active = document.activeElement;
    const focusLost = !active || active === document.body || active === returnFocus;
    if (page === "settings" && focusLost) {
      focusTarget?.focus();
      // A new error takes space from the page, and an element that kept the focus does not scroll.
      focusTarget?.scrollIntoView({ block: "nearest" });
    }
  }

  async function revealFile(path: string, button: HTMLButtonElement) {
    const operation = recordingOperation;
    const returnFocus = focusedOrNull(button);
    revealingOperation = operation;
    revealError = "";
    try {
      await invoke("reveal_in_folder", { path });
    } catch (error) {
      if (operation === recordingOperation && !recording) revealError = formatError(error);
    } finally {
      if (operation === revealingOperation) revealingOperation = undefined;
    }
    if (!otherBusy) await restoreOtherOperationFocus(() => button, returnFocus);
  }

  function closeUpdate() {
    updateOpen = false;
    updateTrigger?.focus();
  }

  function dismissOutsideUpdate(event: Event) {
    if (updateOpen && event.target instanceof Element && !event.target.closest(".update-notice")) {
      updateOpen = false;
    }
  }

  async function showUpdateFailure() {
    if (updateOpen) closeUpdate();
    await tick();
    updateErrorRow?.scrollIntoView({ block: "nearest" });
  }

  async function restartForUpdate(button: HTMLButtonElement) {
    if (disposed || !updatesEnabled) return;
    const operation = updateOperation;
    const returnFocus = focusedOrNull(button);
    otherBusy = true;
    updateError = "";
    try {
      await invoke("restart_for_update");
    } catch (error) {
      if (isCurrentUpdateOperation(operation)) updateError = formatError(error);
    } finally {
      otherBusy = false;
    }
    if (!isCurrentUpdateOperation(operation)) return;
    const restored = await restoreOtherOperationFocus(() => updateOpen ? button : updateTrigger, returnFocus);
    // The returned focus can scroll the error out of a small window.
    if (updateError && restored && document.activeElement === restored && isCurrentUpdateOperation(operation)) {
      await showUpdateFailure();
    }
  }

  // Opening the download page also leaves the other controls available.
  async function openReleasePage() {
    const operation = updateOperation;
    if (disposed || !updatesEnabled || pendingReleasePage === operation) return;
    pendingReleasePage = operation;
    updateError = "";
    try {
      await invoke("open_release_page");
    } catch (error) {
      if (isCurrentUpdateOperation(operation)) {
        updateError = formatError(error);
        if (updateOpen) await showUpdateFailure();
      }
    } finally {
      if (pendingReleasePage === operation) pendingReleasePage = undefined;
    }
  }

  function syncElapsedTimer(elapsedMs: number) {
    if (disposed) return;
    recordingStartedAt = performance.now() - elapsedMs;
    elapsedSeconds = Math.floor(elapsedMs / 1000);
    elapsedTimer ??= setInterval(() => {
      elapsedSeconds = Math.floor((performance.now() - recordingStartedAt) / 1000);
    }, 250);
  }

  function startStatusPolling() {
    if (statusTimer === undefined) {
      statusTimer = setInterval(() => {
        void pollRecordingState();
        void pollUpdateStatus();
        if (postRecordingReload === "pending" && captureMode === "window") void reloadWindows();
      }, 1000);
    }
  }

  function stopElapsedTimer() {
    if (elapsedTimer !== undefined) {
      clearInterval(elapsedTimer);
      elapsedTimer = undefined;
    }
  }

  function stopTimers() {
    for (const finish of inputWaits) finish();
    clearTimeout(hotkeyWriteTimer);
    cancelCountdown();
    stopElapsedTimer();
    if (statusTimer !== undefined) {
      clearInterval(statusTimer);
      statusTimer = undefined;
    }
  }

  async function pollRecordingState() {
    if (disposed || polling || recordingBusy) return;
    polling = true;
    const operation = recordingOperation;

    try {
      const status = await invoke<RecordingStatus>("recording_status");
      if (disposed || operation !== recordingOperation || recordingBusy) return;
      applyRecordingStatus(status);
    } catch (error) {
      if (!disposed && operation === recordingOperation && !recordingBusy) {
        reportRecordingStatusError(error);
      }
    } finally {
      polling = false;
    }
  }

  function reportRecordingStatusError(error: unknown) {
    recordingStatusError = `Could not get recording status: ${formatError(error)}`;
  }

  function setUpdatesEnabled(enabled: boolean) {
    if (disposed || updatesEnabled === enabled) return;
    updatesEnabled = enabled;
    updateOperation++;
    if (enabled) {
      void pollUpdateStatus();
    } else {
      updateOpen = false;
      update = null;
      updateError = "";
    }
  }

  function isCurrentUpdateOperation(operation: number) {
    return !disposed && operation === updateOperation;
  }

  async function pollUpdateStatus() {
    if (disposed || !updatesEnabled || pollingUpdate) return;
    pollingUpdate = true;
    const operation = updateOperation;
    try {
      const status = await invoke<UpdateStatus | null>("update_status");
      if (isCurrentUpdateOperation(operation)) {
        // Never turn a focused download action into a restart during polling.
        if (updateOpen && status?.state !== update?.state) {
          if (status) closeUpdate();
          else {
            updateOpen = false;
            settingsButton?.focus();
          }
        }
        update = status;
      }
    } catch {
      // Keep the last answer. The next poll asks again.
    } finally {
      pollingUpdate = false;
      // If reenabled during this request, fetch fresh status as soon as it finishes.
      if (operation !== updateOperation) void pollUpdateStatus();
    }
  }

  // A tray exit still needs to report failures the hidden page has received.
  function acknowledgeVisibleFailure() {
    if (disposed || document.hidden || page !== "main" || !lastStatusError ||
        (lastStatusError !== completionError && lastStatusError !== errorMessage) ||
        acknowledgedFailureSerial === lastFailureSerial) return;
    acknowledgedFailureSerial = lastFailureSerial;
    void invoke("acknowledge_recording_failure", { failureSerial: lastFailureSerial }).catch(() => {});
  }

  function applyRecordingStatus(status: RecordingStatus) {
    if (status.finalizing) {
      // The snapshot is from the last poll and may predate the recording, so it is not applied.
      recordingFinalizing = true;
      cancelCountdown();
      stopElapsedTimer();
      return false;
    }
    recordingFinalizing = false;
    recordingStatusError = "";
    const changedSession = status.session_serial !== sessionSerial;
    sessionSerial = status.session_serial;
    sessionSettings = status.recording ? status.settings : null;
    const newFailure = (status.error !== null &&
      (status.error !== lastStatusError || status.failure_serial !== lastFailureSerial)) ||
      (status.failed_confirmation !== null && status.failed_confirmation !== lastFailedConfirmation);
    lastFailedConfirmation = status.failed_confirmation;
    lastStatusError = status.error;
    lastFailureSerial = status.failure_serial;
    const ended = recording && !status.recording;
    const newSave = !status.recording && status.saved_path !== null && status.session_serial !== lastSavedSessionSerial;
    // A new recording or result supersedes errors from older requests.
    if (changedSession || newFailure || newSave || ended) recordingOperation++;
    const nextSavedPath = status.recording ? "" : status.saved_path ?? "";
    const nextCompletionError = !status.recording && status.error !== null &&
      (status.settings !== null || status.confirmation_error !== null || hasRecordingRecovery(status.error)) ? status.error : "";
    if (changedSession || newFailure || newSave || nextSavedPath !== savedPath || nextCompletionError !== completionError) {
      revealError = "";
    }
    savedPath = nextSavedPath;
    completionError = nextCompletionError;
    savedByHotkey = !status.recording && status.saved_by_hotkey;
    savedByTimeLimit = !status.recording && status.stopped_by_time_limit;

    if (countdown && (status.recording || newSave || newFailure)) cancelCountdown();
    if (status.recording) {
      if (!recording && document.activeElement?.closest("fieldset.settings")) {
        void restoreFocus(() => backButton, document.activeElement);
      }
      syncElapsedTimer(status.elapsed_ms);
      if (!recording || changedSession) {
        errorMessage = "";
        updateError = "";
      }
      fromCli = status.from_cli;
    }
    if (ended) stopElapsedTimer();
    recording = status.recording;
    if (newSave) {
      lastSavedSessionSerial = status.session_serial;
      errorMessage = "";
    }
    if (newFailure) {
      failureAnnouncement++;
      errorMessage = status.confirmation_error ?? (nextCompletionError ? "" : status.error ?? "");
      void tick().then(acknowledgeVisibleFailure);
    }
    warningMessage = status.warning ?? "";
    // A whole recording can happen between polls.
    if (!ended && !newSave && !newFailure) return false;
    // The recorded window may have closed, and the focus can return before the end is known here.
    // Wait for a pending Stop to unlock the list.
    if (captureMode === "window") {
      postRecordingReload = "pending";
      void tick().then(reloadWindows);
    }
    return showRecordingResult();
  }

  function formatElapsed(seconds: number) {
    const hours = Math.floor(seconds / 3600);
    const twoDigits = (value: number) => value.toString().padStart(2, "0");
    const rest = `${twoDigits(Math.floor(seconds / 60) % 60)}:${twoDigits(seconds % 60)}`;
    return hours ? `${hours}:${rest}` : rest;
  }

  function formatError(error: unknown) {
    return error && typeof error === "object" && "message" in error && typeof error.message === "string"
      ? error.message
      : String(error);
  }

  async function openSettingsPage() {
    cancelCountdown();
    updateOpen = false;
    showSettingsSaveErrorOnMain = false;
    page = "settings";
    refreshHotkeyLabel();
    await tick();
    settingsHeading?.focus();
  }

  async function showMainPage(focusSettingsButton: boolean) {
    void cancelHotkeyCapture();
    page = "main";
    void tick().then(acknowledgeVisibleFailure);
    if (focusSettingsButton) {
      await tick();
      settingsButton?.focus();
    }
  }

  function showRecordingResult() {
    if (page !== "settings") return false;
    const active = document.activeElement;
    void showMainPage(active === document.body || (settingsPage?.contains(active) ?? false));
    return true;
  }

  // The second click of a double-click would undo the first.
  function isRepeatedClick(event: MouseEvent) {
    return event.detail > 1;
  }

  function toggleSettingsPage(event: MouseEvent) {
    if (isRepeatedClick(event)) return;
    if (page === "settings") {
      void showMainPage(true);
    } else {
      void openSettingsPage();
    }
  }

  function isPickerOpen(select: HTMLSelectElement) {
    try {
      return select.matches(":open");
    } catch {
      return false;
    }
  }

  function openPickers() {
    return Array.from(document.querySelectorAll("select")).filter(isPickerOpen);
  }

  // A base-select picker does not close with blur() or hidePopover(), so
  // set appearance back to auto once to force layout, then restore it on the next frame to close it.
  async function closeOpenPickers() {
    if (!supportsBaseSelect) return;
    const openSelects = openPickers();
    if (openSelects.length === 0) return;
    for (const select of openSelects) {
      select.style.appearance = "auto";
      void select.offsetHeight;
    }
    await new Promise((resolve) => requestAnimationFrame(resolve));
    for (const select of openSelects) {
      select.style.appearance = "";
    }
  }

  // Convert the stored form (Super, KeyR, Digit1) to the display form (Win, R, 1).
  function formatHotkey(value: string, keyLabel?: string | null) {
    const parts = value.split("+");
    if (keyLabel) parts[parts.length - 1] = keyLabel;
    return parts
      .map((part) => {
        if (/^super$/i.test(part)) return "Win";
        const key = /^(?:key|digit)(\w)$/i.exec(part);
        return key ? key[1].toUpperCase() : part;
      })
      .join("+");
  }

  function queueHotkey<T>(task: () => Promise<T>): Promise<T> {
    const result = hotkeyQueue.then(task);
    hotkeyQueue = result.catch(() => undefined);
    return result;
  }

  function applyHotkeyStatus(status: HotkeyStatus) {
    if (disposed) return;
    const { hotkey, hotkey_enabled, registered } = status;
    registeredHotkey = registered ? hotkey : null;
    hotkeyKeyLabel = status.key_label;
    if (hotkey !== settings.hotkey || hotkey_enabled !== settings.hotkey_enabled) {
      settings = { ...settings, hotkey, hotkey_enabled };
    }
  }

  // The user may have switched the keyboard layout.
  function refreshHotkeyLabel() {
    if (linux) return;
    void queueHotkey(async () => {
      hotkeyKeyLabel = await invoke<string | null>("hotkey_key_label");
    });
  }

  function hotkeyStatusFromError(error: unknown): HotkeyStatus | undefined {
    if (!error || typeof error !== "object" || !("status" in error)) return;
    const { status } = error;
    if (!status || typeof status !== "object") return;
    if ("hotkey" in status && typeof status.hotkey === "string" &&
        "hotkey_enabled" in status && typeof status.hotkey_enabled === "boolean" &&
        "registered" in status && typeof status.registered === "boolean") {
      return status as HotkeyStatus;
    }
  }

  function invokeHotkey(
    command: "begin_hotkey_capture" | "end_hotkey_capture" | "apply_hotkey",
    args?: { hotkey: string },
  ) {
    return queueHotkey(async () => {
      try {
        applyHotkeyStatus(await invoke<HotkeyStatus>(command, args));
      } catch (error) {
        const status = hotkeyStatusFromError(error);
        if (status) applyHotkeyStatus(status);
        else if (!disposed) registeredHotkey = undefined;
        throw error;
      }
    });
  }

  async function restoreHotkey() {
    const attempt = hotkeyAttempt;
    try {
      await invokeHotkey("end_hotkey_capture");
      if (!disposed && attempt === hotkeyAttempt) hotkeyError = "";
    } catch (error) {
      if (!disposed && attempt === hotkeyAttempt) hotkeyError = formatError(error);
    }
  }

  function isCurrentAttempt(attempt: number) {
    return !disposed && attempt === hotkeyAttempt && hotkeyCapture === "starting";
  }

  // Accept key input only after the current hotkey has been stopped.
  async function beginHotkeyCapture() {
    if (hotkeyCapture !== "idle" || busy || recording || !settingsLoaded) return;
    const attempt = ++hotkeyAttempt;
    hotkeyCapture = "starting";
    hotkeyRuleError = "";
    settingsError = "";
    hotkeyError = "";
    try {
      await invokeHotkey("begin_hotkey_capture");
      if (!isCurrentAttempt(attempt)) return;
      hotkeyCapture = "capturing";
      await tick();
      hotkeyHint?.scrollIntoView({ block: "nearest" });
    } catch (error) {
      if (isCurrentAttempt(attempt)) {
        hotkeyCapture = "idle";
        hotkeyError = formatError(error);
      }
    }
  }

  // Canceling a pending start also queues an end request behind it, so the backend always reverts.
  async function cancelHotkeyCapture() {
    pendingHotkey = null;
    if (hotkeyCapture !== "starting" && hotkeyCapture !== "capturing") return;
    hotkeyAttempt++;
    hotkeyCapture = "idle";
    hotkeyRuleError = "";
    await restoreHotkey();
  }

  async function applyHotkey(hotkey: string, returnFocus: HTMLElement | undefined) {
    pendingHotkey = null;
    hotkeyAttempt++;
    hotkeyCapture = "applying";
    hotkeyRuleError = "";
    settingsError = "";
    hotkeyError = "";
    otherBusy = true;
    try {
      await invokeHotkey("apply_hotkey", { hotkey });
    } catch (error) {
      hotkeyError = formatError(error);
    } finally {
      otherBusy = false;
      hotkeyCapture = "idle";
    }
    // Return focus that was lost to disabling during apply to the element that was used.
    await tick();
    const active = document.activeElement;
    const focusLost = !active || active === document.body || active === returnFocus;
    if (page === "settings" && focusLost) {
      returnFocus?.focus();
      // A new error takes space from the page, as in persistSettings.
      returnFocus?.scrollIntoView({ block: "nearest" });
    }
  }

  async function handleHotkeyKeydown(event: KeyboardEvent) {
    if (hotkeyCapture === "starting") {
      if (event.key === "Escape") {
        event.preventDefault();
        void cancelHotkeyCapture();
      } else if (event.key !== "Tab") {
        event.preventDefault();
      }
      return;
    }
    if (hotkeyCapture !== "capturing") return;
    // keyCode 229 means that an IME handles the key.
    if (event.isComposing || event.key === "Process" || (!linux && event.keyCode === 229)) return;
    if (event.key === "Tab" && !event.ctrlKey && !event.altKey && !event.metaKey) {
      void cancelHotkeyCapture();
      return;
    }
    event.preventDefault();
    if (event.repeat) return;
    if (["Control", "Shift", "Alt", "Meta", "OS", "AltGraph"].includes(event.key)) return;
    if (event.key === "Escape") {
      void cancelHotkeyCapture();
      return;
    }
    // The first combination stands until its key is released, as it does where it is registered at once.
    if (pendingHotkey) return;

    const modifiers: string[] = [];
    if (event.ctrlKey) modifiers.push("Ctrl");
    if (event.altKey) modifiers.push("Alt");
    if (event.shiftKey) modifiers.push("Shift");
    if (event.metaKey) modifiers.push("Super");
    let code = event.code;
    if (linux) {
      // X11 registers the key that types this letter. With several layouts it can be another key.
      if (/^[a-z]$/i.test(event.key)) code = `Key${event.key.toUpperCase()}`;
    } else {
      // Windows registers a virtual key, and the layout decides which position sends it.
      const attempt = hotkeyAttempt;
      code = (await invoke<string | null>("hotkey_key_name", { virtualKey: event.keyCode })) ?? "";
      if (disposed || attempt !== hotkeyAttempt) return;
    }
    const keyName = code.toUpperCase();
    const standalone = functionKey.test(keyName) || standaloneKeys.has(keyName);
    if (!standalone && !typingKey.test(keyName) && !keysNeedingModifier.has(keyName)) {
      hotkeyRuleError = "invalidHotkey";
      return;
    }
    if (modifiers.length === 0 && !standalone) {
      hotkeyRuleError = "hotkeyModifierRule";
      return;
    }
    const hotkey = [...modifiers, code].join("+");
    if (linux) {
      // X11 repeats a key that is still down into a hotkey registered meanwhile, which would
      // start a recording. Register once the key is up.
      pendingHotkey = { hotkey, code: event.code };
      return;
    }
    void applyHotkey(hotkey, hotkeyButton);
  }

  function handleHotkeyKeyup(event: KeyboardEvent) {
    if (hotkeyCapture !== "capturing" || pendingHotkey?.code !== event.code) return;
    void applyHotkey(pendingHotkey.hotkey, hotkeyButton);
  }

  function handleWindowKeydown(event: KeyboardEvent) {
    if (event.key === "Enter") {
      if (enterDown && event.repeat && event.target instanceof HTMLButtonElement) event.preventDefault();
      enterDown = true;
    }
    if (event.key === "Escape") {
      if (updateOpen) closeUpdate();
      cancelCountdown();
    }
    if (isReloadKey(event)) {
      event.preventDefault();
      if (page === "main" && !targetsLocked) void refreshTargets();
    }
  }
</script>

<svelte:document onvisibilitychange={acknowledgeVisibleFailure} />
<svelte:window
  onpointerdown={dismissOutsideUpdate}
  onfocusin={dismissOutsideUpdate}
  onkeydown={handleWindowKeydown}
  onkeyup={(event) => { if (event.key === "Enter") enterDown = false; }}
  onblur={() => (enterDown = false)}
  onfocus={() => {
    refreshHotkeyLabel();
    if (captureMode === "window") void reloadWindows();
  }}
  oncontextmenu={blockReloadMenu}
/>

{#snippet refreshControl(label: string)}
  <button
    type="button"
    class="secondary refresh"
    bind:this={refreshButton}
    aria-label={label}
    title={label}
    onclick={refreshTargets}
  >
    <Icon name="refresh" />
  </button>
{/snippet}

{#snippet openFolder(path: string)}
  <button
    type="button"
    class="secondary"
    disabled={busy || recording || countdown > 0 || revealingOperation === recordingOperation}
    onclick={(event) => void revealFile(path, event.currentTarget)}
  >
    <Icon name="folderOpen" />
    {messages.openFolder}
  </button>
{/snippet}

{#snippet selectButton(label: string, lang?: Locale)}
  {#if supportsBaseSelect}
    <!-- WebView2 updates selectedcontent before change, triggering Svelte's observer
         to restore the old value. Render the label from state in a stable span. -->
    <button type="button">
      <span class="select-label" {lang}>{label}</span>
      <Icon name="chevronDown" />
    </button>
  {/if}
{/snippet}

<div class="app" class:localizing={!languageReady}>
  <TitleBar
    {messages}
    onsettings={toggleSettingsPage}
    settingsActive={page === "settings"}
    bind:settingsButton
  >
    {#if update && page === "main"}
      <div class="update-notice">
        <button
          type="button"
          class="update-trigger"
          bind:this={updateTrigger}
          aria-expanded={updateOpen}
          aria-controls="update-panel"
          aria-label={messages.updateLabel[update.state]}
          title={messages.updateLabel[update.state]}
          onclick={(event) => {
            if (!isRepeatedClick(event)) updateOpen = !updateOpen;
          }}
        >
          <Icon name="refresh" />
          <span>{messages.updateLabel[update.state]}</span>
          <Icon name="chevronDown" />
        </button>
        <div class="update-panel" id="update-panel" data-tauri-drag-region="false" hidden={!updateOpen}>
          <div class="update-heading">
            <strong id="update-version">pxlspool {update.version}</strong>
            <button type="button" class="ghost icon-button" aria-label={messages.closeUpdate} onclick={closeUpdate}>
              <Icon name="close" />
            </button>
          </div>
          <p id="update-message">{messages.updateDetails[update.state]}</p>
          <button
            type="button"
            class="secondary"
            aria-describedby="update-version update-message"
            disabled={update.state === "ready" && targetsLocked}
            onclick={(event) => update?.state === "ready"
              ? void restartForUpdate(event.currentTarget)
              : void openReleasePage()}
          >
            {update.state === "ready" ? messages.restartNow : messages.openDownloadPage}
          </button>
        </div>
      </div>
    {/if}
  </TitleBar>

  <main class="content" bind:this={contentArea}>
    {#if page === "main"}
      <div class="main-view">
        <fieldset class="target" disabled={targetsLocked}>
          <legend class="target-label" class:next={recording && fromCli}>
            {recording && fromCli ? messages.nextRecordingTarget : messages.recordingTarget}
          </legend>
          {#if !windowOnly}
            <div class="segmented">
              <label class="segment">
                <input
                  class="visually-hidden"
                  type="radio"
                  name="capture-mode"
                  value="monitor"
                  bind:group={captureMode}
                />
                <span class="segment-face">
                  <Icon name="desktop" />
                  {messages.monitor}
                </span>
              </label>
              <label class="segment">
                <input
                  class="visually-hidden"
                  type="radio"
                  name="capture-mode"
                  value="window"
                  bind:group={captureMode}
                  onchange={() => void reloadWindows()}
                />
                <span class="segment-face">
                  <Icon name="window" />
                  {messages.window}
                </span>
              </label>
              <label class="segment">
                <input
                  class="visually-hidden"
                  type="radio"
                  name="capture-mode"
                  value="region"
                  bind:group={captureMode}
                />
                <span class="segment-face">
                  <Icon name="region" />
                  {messages.region}
                </span>
              </label>
            </div>
          {/if}

          {#if captureMode !== "window"}
            <div class="field">
              <label class="visually-hidden" for="monitor">{messages.monitorToRecord}</label>
              <div class="inline">
                <select
                  id="monitor"
                  bind:value={() => selectedMonitorIndex, selectMonitor}
                  disabled={monitors.length === 0}
                >
                  {@render selectButton(monitorSelectLabel)}
                  {#if monitors.length === 0}
                    <option value={selectedMonitorIndex}>{monitorSelectLabel}</option>
                  {:else}
                    {#if selectedMonitorIndex === null}
                      <option value={null} disabled>{messages.selectTarget.monitor}</option>
                    {/if}
                    {#each monitors as monitor (monitor.index)}
                      <option value={monitor.index}>{messages.monitorOption(monitor)}</option>
                    {/each}
                  {/if}
                </select>
                {#if captureMode === "region"}
                  <button
                    type="button"
                    class="secondary region-button"
                    aria-describedby="region-summary"
                    disabled={selectedMonitorIndex == null}
                    bind:this={regionButton}
                    onclick={() => void selectRegion()}
                  >
                    <Icon name="region" />
                    {currentRegion ? messages.adjustRegion : messages.selectRegion}
                  </button>
                {/if}
                {@render refreshControl(messages.refreshMonitors)}
              </div>
              {#if captureMode === "region"}
                {@const summary = currentRegion
                  ? messages.regionSummary(currentRegion)
                  : messages.noRegion}
                <p class="region-summary" id="region-summary" title={summary}>{summary}</p>
              {/if}
            </div>
          {:else}
            <div class="field">
              <label class="visually-hidden" for="window">{messages.windowToRecord}</label>
              <div class="inline">
                <select
                  id="window"
                  bind:value={selectedWindowHwnd}
                  disabled={windows.length === 0}
                >
                  {@render selectButton(windowSelectLabel)}
                  {#if windows.length === 0}
                    <option value={selectedWindowHwnd}>{windowSelectLabel}</option>
                  {:else}
                    {#if selectedWindowHwnd === null}
                      <option value={null} disabled>{messages.selectTarget.window}</option>
                    {/if}
                    {#each windows as win (win.hwnd)}
                      <option value={win.hwnd}>{win.title}</option>
                    {/each}
                  {/if}
                </select>
                {@render refreshControl(messages.refreshWindows)}
              </div>
              {#if windowOnly && initialized}
                <p class="target-hint" role="status">
                  {windows.length === 0 ? messages.noX11WindowsHint : messages.x11WindowsOnly}
                </p>
              {/if}
            </div>
          {/if}
        </fieldset>

        {#if savedPath || displayedCompletionError || displayedWarning || displayedError ||
          displayedHotkeyTargetError || displayedTargetListError || displayedMainSettingsError ||
          displayedRevealError || displayedRecordingStatusError || displayedUpdateError}
          <div class="status" bind:this={resultArea}>
            {#if displayedCompletionError}
              <div class="error error-row">
                {#key lastFailureSerial}
                  <p role="alert">{displayedCompletionError}</p>
                {/key}
                {#if errorVideoPath !== null}
                  {@render openFolder(errorVideoPath)}
                {/if}
              </div>
            {:else if savedPath}
              <div class="saved-row">
                <p class="saved" title={savedPath}>
                  {savedPrefix}
                  {savedPath}
                </p>
                {@render openFolder(savedPath)}
              </div>
            {/if}

            {#if displayedWarning}
              <p class="warning">{displayedWarning}</p>
            {/if}

            {#if displayedError}
              {#key failureAnnouncement}
                <p class="error" role="alert">{displayedError}</p>
              {/key}
            {/if}

            {#if displayedHotkeyTargetError}
              <p class="error" role="alert">{displayedHotkeyTargetError}</p>
            {/if}

            {#if displayedTargetListError}
              <p class="error" role="alert">{displayedTargetListError}</p>
            {/if}

            {#if displayedMainSettingsError}
              <p class="error" role="alert">{displayedMainSettingsError}</p>
            {/if}

            {#if displayedRevealError}
              <p class="error" role="alert">{displayedRevealError}</p>
            {/if}

            {#if displayedRecordingStatusError}
              <p class="error" role="alert">{displayedRecordingStatusError}</p>
            {/if}

            {#if displayedUpdateError}
              <p class="error" role="alert" bind:this={updateErrorRow}>{displayedUpdateError}</p>
            {/if}
          </div>
        {/if}
      </div>
    {:else}
      <section
        class="settings-page"
        aria-labelledby="settings-heading"
        bind:this={settingsPage}
      >
        <div class="page-header">
          <button
            type="button"
            class="ghost icon-button"
            aria-label={messages.back}
            bind:this={backButton}
            title={messages.back}
            onclick={() => void showMainPage(true)}
          >
            <Icon name="back" />
          </button>
          <h1 id="settings-heading" tabindex="-1" bind:this={settingsHeading}>{messages.settings}</h1>
        </div>
        {#if recording}
          <p class="locked-hint">{messages.settingsLockedWhileRecording}</p>
        {/if}

        <fieldset
          class="settings"
          aria-labelledby="settings-heading"
          disabled={settingsDisabled}
        >
          <div class="field">
            <label for="language">{messages.language}</label>
            <select
              id="language"
              value={languagePreference}
              onchange={(event) =>
                void changeSetting("language", event.currentTarget.value as LanguagePreference)}
            >
              {@render selectButton(languageOptions[languagePreference].label, languageOptions[languagePreference].lang)}
              {#each Object.entries(languageOptions) as [value, option] (value)}
                <option {value} lang={option.lang}>{option.label}</option>
              {/each}
            </select>
          </div>

          <div class="encoding-fields">
            <div class="field">
              <label for="codec">{messages.codec}</label>
              <select
                id="codec"
                value={settings.codec}
                onchange={(event) =>
                  void changeSetting("codec", event.currentTarget.value as Codec)}
              >
                {@render selectButton(codecLabels[settings.codec])}
                {#each Object.entries(codecLabels) as [value, label] (value)}
                  <option {value}>{label}</option>
                {/each}
              </select>
            </div>

            <div class="field">
              <label for="preset">{messages.qualityPreset}</label>
              <select
                id="preset"
                value={qualityPreset}
                disabled={settings.codec === "lossless"}
                onchange={(event) =>
                  void changeQuality(event.currentTarget.value as Preset | "custom")}
              >
                {@render selectButton(messages.presetLabels[qualityPreset])}
                {#each qualityOptions as value (value)}
                  <option {value}>{messages.presetLabels[value]}</option>
                {/each}
              </select>
            </div>

            <div class="field">
              <label for="fps">{messages.frameRate}</label>
              <select
                id="fps"
                value={settings.fps}
                onchange={(event) =>
                  void changeSetting("fps", Number(event.currentTarget.value))}
              >
                {@render selectButton(frameRateLabel(settings.fps))}
                {#each [30, 60] as fps (fps)}
                  <option value={fps}>{frameRateLabel(fps)}</option>
                {/each}
              </select>
            </div>
          </div>

          {#if customBitrate}
            <div class="field">
              <label for="video-bitrate">
                {messages.videoBitrate}
                {#if draftKbps !== settings.video_bitrate_kbps}
                  <span class="not-applied">{messages.notApplied}</span>
                {/if}
              </label>
              <form class="inline" novalidate onsubmit={submitBitrate}>
                <input
                  id="video-bitrate"
                  type="number"
                  inputmode="numeric"
                  min="500"
                  max="200000"
                  step="1"
                  value={bitrateDraft}
                  oninput={(event) => editBitrate(event.currentTarget.value)}
                  bind:this={bitrateInput}
                  disabled={settings.codec === "lossless"}
                  aria-invalid={bitrateError}
                  aria-describedby={bitrateError ? "video-bitrate-error" : undefined}
                />
                <button type="submit" class="secondary" disabled={settings.codec === "lossless"}>
                  {messages.apply}
                </button>
              </form>
              {#if bitrateError}
                <p id="video-bitrate-error" class="error" role="alert" bind:this={bitrateErrorRow}>{messages.videoBitrateRange}</p>
              {/if}
            </div>
          {/if}

          <div class="field">
            <label for="save-dir">
              {messages.saveFolder}
              {#if saveDirDraft !== settings.save_dir}
                <span class="not-applied">{messages.notApplied}</span>
              {/if}
            </label>
            <form class="inline" onsubmit={submitSaveDir}>
              <input id="save-dir" type="text" bind:value={saveDirDraft} bind:this={saveDirInput} />
              <button type="submit" class="secondary">{messages.apply}</button>
            </form>
          </div>

          <div class="checkbox-grid">
            <label class="checkbox">
              <input
                type="checkbox"
                checked={settings.with_cursor}
                onchange={(event) =>
                  void changeSetting("with_cursor", event.currentTarget.checked)}
              />
              {messages.includeCursor}
            </label>

            <label class="checkbox">
              <input
                type="checkbox"
                checked={settings.with_audio}
                onchange={(event) =>
                  void changeSetting("with_audio", event.currentTarget.checked)}
              />
              {messages.recordSystemAudio}
            </label>

            <div class="input-log">
              <label class="checkbox">
                <input
                  type="checkbox"
                  checked={settings.with_input_log}
                  aria-describedby="input-log-hint input-log-caution"
                  onchange={(event) =>
                    void changeSetting("with_input_log", event.currentTarget.checked)}
                />
                {messages.logInput}
              </label>
              <p id="input-log-hint">{messages.inputLogHint}</p>
              <p id="input-log-caution">
                <strong>{messages.inputLogCautionLabel}</strong>{messages.inputLogCaution}
              </p>
            </div>

            <label class="checkbox">
              <input
                type="checkbox"
                checked={settings.minimize_on_start}
                onchange={(event) =>
                  void changeSetting("minimize_on_start", event.currentTarget.checked)}
              />
              {messages.minimizeOnStart}
            </label>

            {#if !linux}
              <label class="checkbox">
                <input
                  type="checkbox"
                  checked={settings.minimize_to_tray}
                  onchange={(event) =>
                    void changeSetting("minimize_to_tray", event.currentTarget.checked)}
                />
                {messages.minimizeToTray}
              </label>
            {/if}

            <label class="checkbox">
              <input
                type="checkbox"
                checked={pendingHotkeyEnabled ?? settings.hotkey_enabled}
                onchange={(event) =>
                  void changeSetting("hotkey_enabled", event.currentTarget.checked)}
              />
              {messages.enableHotkey(hotkeyDisplay)}
            </label>

            <label class="checkbox">
              <input
                id="start-countdown"
                type="checkbox"
                checked={settings.start_countdown}
                onchange={(event) =>
                  void changeSetting("start_countdown", event.currentTarget.checked)}
              />
              {messages.startCountdown}
            </label>

            <div class="auto-update">
              <label class="checkbox">
                <input
                  type="checkbox"
                  checked={settings.auto_update}
                  aria-describedby="auto-update-hint"
                  onchange={(event) =>
                    void changeSetting("auto_update", event.currentTarget.checked)}
                />
                {messages.autoUpdate}
              </label>
              <p id="auto-update-hint">{messages.autoUpdateHint(linux)}</p>
            </div>
          </div>

          <div class="field">
            <span class="field-label" id="hotkey-label">{messages.recordingHotkey}</span>
            <div class="inline">
              <button
                type="button"
                class="secondary hotkey-capture"
                class:capturing={hotkeyCapture === "starting" || hotkeyCapture === "capturing"}
                aria-labelledby="hotkey-label"
                aria-describedby="hotkey-value hotkey-status"
                bind:this={hotkeyButton}
                onclick={() => void beginHotkeyCapture()}
                onkeydown={handleHotkeyKeydown}
                onkeyup={handleHotkeyKeyup}
                onblur={() => void cancelHotkeyCapture()}
              >
                <span id="hotkey-value">
                  {hotkeyCapture === "starting"
                    ? messages.preparingHotkey
                    : hotkeyCapture === "capturing"
                      ? messages.pressKeys
                      : hotkeyDisplay}
                </span>
              </button>
              <button
                type="button"
                class="secondary"
                onclick={(event) => void applyHotkey(defaultHotkey, event.currentTarget)}
              >
                {messages.resetHotkey}
              </button>
            </div>
            <p
              id="hotkey-status"
              class="hotkey-status"
              class:invalid={hotkeyRuleError !== ""}
              aria-live="polite"
              bind:this={hotkeyHint}
            >
              {#if hotkeyCapture === "capturing"}
                {hotkeyRuleError ? messages[hotkeyRuleError] : messages.pressKeyCombination}
              {/if}
            </p>
          </div>
        </fieldset>
      </section>
    {/if}
  </main>
  {#if page === "main"}
    <div class="action-bar">
      <div class="action-details">
        <div class="action-status">
          {#if countdown}
            <p class="recording">{messages.countingDown(countdown)}</p>
          {:else if recording && !recordingControlBusy}
            <p class="recording">
              <span class="dot" aria-hidden="true"></span>
              {messages.recording}
              <span class="elapsed">{formatElapsed(elapsedSeconds)}</span>
            </p>
          {/if}
          {#if hotkeyWorks && !countdown && !recordingFinalizing && (recording || hotkeyTargetError !== null || readyHotkey)}
            <p class="hotkey-hint">
              {recording ? messages.hotkeyStops(hotkeyDisplay)
                : hotkeyTargetError !== null ? messages.hotkeyTargetUpdateFailed
                : messages.hotkeyStarts(hotkeyDisplay)}
            </p>
          {/if}
        </div>
        {#if settingsLoaded || sessionSettings}
          <p class="summary">{settingsSummary}</p>
        {/if}
      </div>

      <button
        type="button"
        class="record-button"
        class:stop={recording}
        bind:this={recordButton}
        disabled={recordingControlBusy || (!recording && (selectingRegion || !targetIsSelected()))}
        onpointerdown={(event) => {
          if (event.button === 0) pointerPress = captureRecordPress();
        }}
        onkeydown={(event) => {
          if (event.key === " " && !event.repeat) spacePress = captureRecordPress();
        }}
        onkeyup={(event) => {
          if (event.key !== " ") return;
          if (spacePress && !spacePress()) event.preventDefault();
          spacePress = undefined;
        }}
        onclick={(event) => {
          if (isRepeatedClick(event) || (event.detail && pointerPress && !pointerPress())) return;
          void toggleRecording();
        }}
      >
        <Icon name={countdown ? "close" : recording ? "stop" : "record"} />
        {recordingControlBusy ? messages.processing
          : countdown ? messages.cancel
          : recording ? messages.stopRecording
          : settings.start_countdown ? messages.delayedStart
          : messages.startRecording}
      </button>
    </div>
  {:else if displayedHotkeyError || displayedSettingsError || displayedRecordingStatusError}
    <div class="settings-errors">
      {#if displayedHotkeyError}
        <p class="error" role="alert">{displayedHotkeyError}</p>
      {/if}
      {#if displayedSettingsError}
        <p class="error" role="alert">{displayedSettingsError}</p>
      {/if}
      {#if displayedRecordingStatusError}
        <p class="error" role="alert">{displayedRecordingStatusError}</p>
      {/if}
    </div>
  {/if}
  <p class="visually-hidden" role="status">{announcement}</p>
  <!-- A region of its own, because a screen reader reads a whole region again when a part changes. -->
  <p class="visually-hidden" role="status">{updateMessage}</p>
</div>

<style>
  :global(:root) {
    --canvas: #f6f7fa;
    --surface: #ffffff;
    --surface-subtle: #eef0f5;
    --panel-border: #dce1e9;
    --control-border: #838b9c;
    --text: #192133;
    --text-muted: #505c70;
    --accent: #3453c7;
    --accent-text: #2846b5;
    --accent-soft: #e7edff;
    --accent-hover: #2945b5;
    --accent-pressed: #21388f;
    --danger: #a32338;
    --danger-solid: #b5253e;
    --danger-hover: #992139;
    --success: #247150;
    --error-bg: #fff0f2;
    --success-bg: #e9f5ee;
    --warning: #755015;
    --warning-border: #996320;
    --warning-bg: #fff4db;
    --focus: #3453c7;
    --font: "Segoe UI Variable Text", "Segoe UI", "Yu Gothic UI", Meiryo, sans-serif;
    --picker-surface: var(--surface);
    --picker-shadow:
      0 12px 32px rgb(16 24 40 / 16%), 0 2px 8px rgb(16 24 40 / 10%);
    color-scheme: light;
    font-family: var(--font);
    color: var(--text);
    background: var(--canvas);
    font-synthesis: none;
    text-rendering: optimizeLegibility;
  }

  :global(html),
  :global(body) {
    height: 100%;
    overflow: hidden;
  }

  :global(body) {
    margin: 0;
    color: var(--text);
    background: var(--canvas);
    font-size: 13px;
    font-weight: 400;
    line-height: 1.5;
  }

  /* Keep the caption, recording action and settings errors outside the scrolling content. */
  .app {
    position: relative;
    --gutter: clamp(12px, 4cqi, 24px);
    --control-height: 36px;
    container: recorder / size;
    height: 100%;
    display: flex;
    flex-direction: column;
  }

  .update-notice {
    align-self: center;
    margin-right: 4px;
  }

  button.update-trigger {
    height: 24px;
    padding: 0 9px;
    border-radius: 12px;
    border-color: transparent;
    display: flex;
    align-items: center;
    gap: 5px;
    font-size: 12px;
    color: var(--accent-text);
    background: var(--accent-soft);
  }

  button.update-trigger:is(:hover, :active, [aria-expanded="true"]):not(:disabled) {
    border-color: var(--accent-text);
    background: var(--accent-soft);
  }

  .update-panel {
    position: absolute;
    z-index: 2;
    top: 34px;
    right: clamp(8px, 100% - 294px, 188px);
    width: min(286px, 100% - 16px);
    max-height: calc(100% - 42px);
    box-sizing: border-box;
    overflow: auto;
    overflow-wrap: anywhere;
    padding: 6px 14px 12px;
    background: var(--picker-surface);
    border: 1px solid var(--panel-border);
    border-radius: 10px;
    box-shadow: var(--picker-shadow);
  }

  .update-heading {
    display: flex;
    align-items: center;
    justify-content: space-between;
    margin-right: -8px;
  }

  .update-panel p {
    margin: 0 0 10px;
    color: var(--text-muted);
  }

  .update-panel .secondary {
    display: flex;
    margin-left: auto;
    max-width: 100%;
    height: auto;
    min-height: 32px;
  }

  @container recorder (width < 460px) {
    button.update-trigger {
      padding: 0 5px;
    }

    .update-trigger span,
    .update-trigger :global(svg:last-child) {
      display: none;
    }
  }

  .app.localizing {
    visibility: hidden;
  }

  .content {
    min-height: 0;
    flex: 1 1 auto;
    overflow: auto;
    scroll-padding-block: 4px;
    scrollbar-width: thin;
  }

  .main-view {
    padding: 16px var(--gutter) 6px;
    display: grid;
    gap: 8px;
  }

  .settings-page {
    padding: 14px var(--gutter) 18px;
    display: grid;
    gap: 12px;
  }

  .page-header {
    min-width: 0;
    padding-bottom: 9px;
    border-bottom: 1px solid var(--panel-border);
    display: flex;
    align-items: center;
    gap: 8px;
  }

  h1 {
    min-width: 0;
    margin: 0;
    font-size: 18px;
    font-weight: 600;
    line-height: 1.5;
  }

  /* This heading exists to receive focus programmatically, so show no outline */
  h1:focus {
    outline: none;
  }

  fieldset {
    min-width: 0;
    margin: 0;
    padding: 0;
    border: 0;
  }

  .visually-hidden {
    position: absolute;
    width: 1px;
    height: 1px;
    margin: -1px;
    padding: 0;
    border: 0;
    overflow: hidden;
    clip: rect(0 0 0 0);
    clip-path: inset(50%);
    white-space: nowrap;
  }

  .target {
    display: grid;
    gap: 8px;
  }

  .target-label {
    margin-bottom: 8px;
    padding: 0;
    font-size: 14px;
    font-weight: 600;
    line-height: 20px;
  }

  .region-summary,
  .target-hint,
  .locked-hint {
    min-width: 0;
    padding-inline: 2px;
    color: var(--text-muted);
    font-size: 12px;
    line-height: 18px;
    overflow-wrap: anywhere;
  }

  .region-summary {
    font-variant-numeric: tabular-nums;
  }

  .segmented {
    min-width: 0;
    display: grid;
    grid-template-columns: repeat(3, minmax(0, 1fr));
    gap: 8px;
  }

  .segment {
    position: relative;
    min-width: 0;
    display: flex;
    cursor: pointer;
  }

  .segment-face {
    box-sizing: border-box;
    min-width: 0;
    min-height: 60px;
    padding: 4px;
    border: 1px solid var(--control-border);
    border-radius: 8px;
    display: flex;
    flex: 1;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    gap: 4px;
    color: var(--text);
    background: var(--surface);
    line-height: 16px;
    white-space: nowrap;
    transition:
      background-color 120ms ease-out,
      border-color 120ms ease-out,
      color 120ms ease-out;
  }

  .segment-face :global(svg) {
    width: 20px;
    height: 20px;
    flex: none;
  }

  .segment input:not(:checked, :disabled) + .segment-face:hover {
    border-color: var(--accent-text);
    background: var(--surface-subtle);
  }

  .segment input:checked + .segment-face {
    border-color: currentColor;
    color: var(--accent-text);
    background: var(--accent-soft);
    box-shadow: inset 0 0 0 1px currentColor;
    font-weight: 600;
  }

  .segment input:disabled + .segment-face {
    color: var(--text-muted);
    background: var(--surface-subtle);
  }

  .segment input:disabled:not(:checked) + .segment-face {
    border-color: var(--panel-border);
  }

  .segment input:focus-visible + .segment-face {
    outline: 2px solid var(--focus);
    outline-offset: 2px;
  }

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

  .field > label,
  .field > .field-label {
    font-size: 12px;
    font-weight: 600;
    line-height: 1.5;
  }

  .settings {
    display: grid;
    gap: 14px;
  }

  .encoding-fields {
    min-width: 0;
    display: grid;
    grid-template-columns: repeat(3, minmax(0, 1fr));
    align-items: end;
    gap: 12px;
  }

  .settings .field > label,
  .settings .field-label {
    color: var(--text-muted);
    overflow-wrap: anywhere;
  }

  .settings .not-applied {
    color: var(--warning);
  }

  .input-log,
  .auto-update {
    grid-column: 1 / -1;
    overflow-wrap: anywhere;
  }

  #input-log-hint,
  #input-log-caution,
  #auto-update-hint {
    margin: 0 0 6px 24px;
    color: var(--text-muted);
    font-size: 12px;
    line-height: 1.5;
  }

  #input-log-hint {
    margin-bottom: 2px;
  }

  /* Only the label takes the warning color, so the caution does not outweigh the description. */
  #input-log-caution strong {
    color: var(--warning);
    font-weight: 600;
  }

  .checkbox-grid {
    min-width: 0;
    padding-block: 6px;
    border-block: 1px solid var(--panel-border);
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 2px 16px;
  }

  .inline {
    min-width: 0;
    display: flex;
    align-items: center;
    gap: 8px;
  }

  select,
  input[type="number"],
  input[type="text"] {
    box-sizing: border-box;
    width: 100%;
    min-width: 0;
    height: var(--control-height);
    padding: 0 11px;
    border: 1px solid var(--control-border);
    border-radius: 7px;
    color: var(--text);
    background: var(--surface);
    font: 400 13px/1.5 var(--font);
    transition:
      background-color 120ms ease-out,
      border-color 120ms ease-out,
      color 120ms ease-out,
      box-shadow 120ms ease-out;
  }

  /* WebKitGTK counts the cut-off end of a long selected title as content of the page, which then
     scrolls sideways. */
  @supports not (appearance: base-select) {
    select {
      contain: layout;
    }
  }

  @supports (appearance: base-select) {
    select,
    ::picker(select) {
      appearance: base-select;
    }

    select {
      /* The UA default for base-select is inline-flex + align-items: normal (stretch).
         That top-aligns the selected text and the icon within the fixed height, so center them */
      align-items: center;
      padding-block: 0;
      cursor: pointer;
    }

    select:hover:not(:disabled) {
      border-color: var(--accent);
    }

    /* The custom button keeps long target names on one truncated line.
       The UA rule `select > button:first-child { all: unset; display: contents;
       interactivity: inert !important }` gets overridden by the button rules above, so
       restore it here explicitly (the :disabled variant matches specificity, so the `button:disabled` rule
       does not win over it when the fieldset is disabled). */
    select > button,
    select > button:disabled {
      all: unset;
      display: contents;
    }

    .select-label {
      min-width: 0;
      flex: 1 1 auto;
      overflow: hidden;
      text-overflow: ellipsis;
      white-space: nowrap;
    }

    select::picker-icon {
      display: none;
    }

    select > button > :global(svg) {
      margin-inline-start: 8px;
      flex: none;
      color: var(--text-muted);
      transition:
        color 120ms ease-out,
        transform 120ms ease-out;
    }

    select:hover:not(:disabled) > button > :global(svg),
    select:open > button > :global(svg) {
      color: var(--accent-text);
    }

    select:open > button > :global(svg) {
      transform: rotate(180deg);
    }

    ::picker(select) {
      box-sizing: border-box;
      inline-size: anchor-size(width);
      min-inline-size: anchor-size(width);
      max-inline-size: calc(100vw - 24px);
      /* Up to 5 items: rows 34px × 5 + row gaps 2px × 4 + top and bottom padding 4px × 2
         + top and bottom border 1px × 2 = 188px. With position-area set, the containing block is
         the area from below the select to the window bottom, so fitting in 100% minus top/bottom margin
         4px × 2 keeps it inside the window. Target lists always open below the select. */
      position-area: block-end span-inline-end;
      position-try-fallbacks: none;
      max-block-size: min(188px, calc(100% - 8px));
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

    /* Exclude the caption when comparing available space and sizing the list above a setting. */
    @position-try --settings-above {
      position-area: block-start span-inline-end;
      inset-block: 32px 0;
      max-block-size: min(188px, calc(100% - 32px - 8px));
    }

    .settings select::picker(select) {
      position-try-fallbacks: --settings-above;
      position-try-order: most-height;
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
      font: 400 13px/1.35 var(--font);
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

  /* Three kinds of buttons: default (primary actions), secondary, ghost (mainly icons) */
  button {
    box-sizing: border-box;
    border: 1px solid var(--accent);
    border-radius: 7px;
    color: white;
    background: var(--accent);
    font: 600 13px/1.5 var(--font);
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
    height: var(--control-height);
    padding: 0 11px;
    border-color: var(--control-border);
    display: inline-flex;
    align-items: center;
    gap: 6px;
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

  button.ghost {
    height: 32px;
    border-color: transparent;
    display: flex;
    align-items: center;
    gap: 8px;
    color: var(--text);
    background: transparent;
  }

  button.ghost:hover:not(:disabled) {
    border-color: transparent;
    background: color-mix(in srgb, var(--text) 8%, transparent);
  }

  button.ghost:active:not(:disabled) {
    border-color: transparent;
    background: color-mix(in srgb, var(--text) 14%, transparent);
    box-shadow: none;
  }

  button.ghost:disabled {
    border-color: transparent;
    background: transparent;
  }

  button.refresh,
  .icon-button {
    width: var(--control-height);
    padding: 0;
    flex: none;
    justify-content: center;
  }

  /* Make the hotkey capture field look close to a text input */
  button.hotkey-capture {
    min-width: 0;
    flex: 1;
    justify-content: flex-start;
    color: var(--text);
    font-weight: 400;
  }

  button.hotkey-capture > span {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  button.hotkey-capture.capturing,
  button.hotkey-capture.capturing:hover {
    border-color: var(--accent);
    color: var(--accent-text);
    background: var(--accent-soft);
  }

  .hotkey-status {
    color: var(--text-muted);
    font-size: 12px;
    line-height: 1.5;
  }

  .hotkey-status.invalid {
    color: var(--danger);
  }

  .inline select,
  .inline input {
    min-width: 0;
    flex: 1;
  }

  .action-bar {
    box-sizing: border-box;
    flex: none;
    padding: 10px var(--gutter);
    border-top: 1px solid var(--panel-border);
    display: grid;
    grid-template-columns: minmax(0, 1fr) clamp(148px, 30cqi, 176px);
    align-items: end;
    gap: 12px;
    background: var(--surface);
  }

  .action-details {
    display: grid;
    align-self: center;
    min-width: 0;
    gap: 3px;
  }

  .action-status {
    min-width: 0;
    display: flex;
    flex-wrap: wrap;
    align-items: baseline;
    align-self: center;
    gap: 3px 12px;
  }

  .settings-errors {
    box-sizing: border-box;
    max-height: 55cqh;
    flex: none;
    padding: 8px var(--gutter);
    border-top: 1px solid var(--panel-border);
    display: grid;
    gap: 8px;
    overflow: auto;
  }

  .record-button {
    width: 100%;
    height: 44px;
    padding: 0 8px;
    border-radius: 8px;
    display: flex;
    align-items: center;
    justify-content: center;
    gap: 7px;
    font-size: 14px;
  }

  .record-button :global(svg) {
    flex: none;
  }

  button.stop {
    border-color: var(--danger-solid);
    background: var(--danger-solid);
  }

  button.stop:hover:not(:disabled) {
    border-color: var(--danger-hover);
    background: var(--danger-hover);
  }

  button.stop:active:not(:disabled) {
    border-color: var(--danger-hover);
    background: var(--danger-hover);
  }

  button:disabled,
  select:disabled,
  input[type="number"]:disabled,
  input[type="text"]:disabled {
    border-color: var(--panel-border);
    color: var(--text-muted);
    background: var(--surface-subtle);
    cursor: default;
    opacity: 1;
  }

  fieldset:disabled,
  fieldset:disabled label,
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

  .status {
    min-width: 0;
    display: grid;
    align-content: start;
    gap: 8px;
  }

  .summary,
  .hotkey-hint {
    min-width: 0;
    color: var(--text-muted);
    font-size: 12px;
    line-height: 16px;
    text-wrap: balance;
    word-break: keep-all;
    overflow-wrap: anywhere;
  }

  .action-status:empty {
    display: none;
  }

  .recording {
    display: flex;
    align-items: center;
    gap: 6px;
    color: var(--danger);
    font-size: 13px;
    font-weight: 600;
    line-height: 18px;
  }

  .elapsed {
    font-size: 16px;
    font-variant-numeric: tabular-nums;
  }

  .dot {
    width: 7px;
    height: 7px;
    border-radius: 50%;
    flex: none;
    background: var(--danger);
  }

  .saved-row {
    min-width: 0;
    padding: 6px 8px 6px 10px;
    border-inline-start: 3px solid var(--success);
    border-radius: 7px;
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 8px 12px;
    color: var(--text);
    background: var(--success-bg);
    animation: state-enter 160ms ease-out;
  }

  /* Truncate a long saved path to 2 lines (the full text stays in the element and also shows in title) */
  .saved {
    min-width: 0;
    flex: 1 1 16rem;
    display: -webkit-box;
    -webkit-line-clamp: 2;
    line-clamp: 2;
    -webkit-box-orient: vertical;
    overflow: hidden;
    line-height: 20px;
    overflow-wrap: anywhere;
  }

  .error-row {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 8px 12px;
  }

  .error-row p {
    min-width: 0;
    flex: 1 1 16rem;
  }

  .saved-row .secondary,
  .error-row .secondary {
    margin-left: auto;
  }

  .error {
    padding: 6px 10px;
    border-inline-start: 3px solid var(--danger);
    border-radius: 7px;
    color: var(--danger);
    background: var(--error-bg);
    line-height: 20px;
    overflow-wrap: anywhere;
    animation: state-enter 160ms ease-out;
  }

  .warning {
    padding: 6px 10px;
    border-inline-start: 3px solid var(--warning-border);
    border-radius: 7px;
    color: var(--warning);
    background: var(--warning-bg);
    line-height: 20px;
    overflow-wrap: anywhere;
    animation: state-enter 160ms ease-out;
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

  @container recorder (max-width: 479px) {
    .encoding-fields {
      grid-template-columns: repeat(2, minmax(0, 1fr));
    }

    .encoding-fields > :last-child {
      grid-column: 1 / -1;
    }

    .checkbox-grid {
      grid-template-columns: minmax(0, 1fr);
    }

    /* Give the summary both columns so the shortcut and elapsed time leave
       room to select a target even at the minimum window size. */
    .action-bar {
      row-gap: 3px;
    }

    .action-details {
      display: contents;
    }

    .summary {
      grid-area: 1 / 1 / 2 / -1;
    }

    .action-status {
      grid-area: 2 / 1;
    }

    .record-button {
      grid-area: 2 / 2;
    }
  }

  @container recorder (max-height: 240px) {
    .main-view {
      --control-height: 32px;
      padding-block: 6px 4px;
    }

    .target-label:not(.next) {
      position: absolute;
      width: 1px;
      height: 1px;
      margin: -1px;
      overflow: hidden;
      clip-path: inset(50%);
      white-space: nowrap;
    }

    .target {
      gap: 5px;
    }

    .target .field {
      gap: 3px;
    }

    .region-summary,
    .target-hint {
      line-height: 16px;
    }

    .segmented {
      gap: 6px;
    }

    .segment-face {
      min-height: 32px;
      padding: 2px;
      flex-direction: row;
      gap: 4px;
      font-size: 12px;
    }

    .segment-face :global(svg) {
      width: 16px;
      height: 16px;
    }

    .action-bar {
      padding-block: 8px;
    }

    .settings-errors {
      padding-block: 4px;
      gap: 4px;
    }

    .settings-errors .error {
      padding-block: 2px;
    }

    .record-button {
      height: 40px;
    }
  }

  @media (prefers-color-scheme: dark) {
    :global(:root) {
      --canvas: #171a22;
      --surface: #20242e;
      --surface-subtle: #292f3d;
      --panel-border: #393f4f;
      --control-border: #7a8499;
      --text: #f0f3fa;
      --text-muted: #b9c1d2;
      --accent: #3b5bd5;
      --accent-text: #b0c0ff;
      --accent-soft: #273656;
      --accent-hover: #4765dc;
      --accent-pressed: #3651bf;
      --danger: #ff9aaa;
      --danger-solid: #b82e49;
      --danger-hover: #a22740;
      --success: #7acaa1;
      --error-bg: #3c2530;
      --success-bg: #20382f;
      --warning: #ffd38a;
      --warning-border: #c48d45;
      --warning-bg: #392e22;
      --focus: #a8baff;
      --picker-surface: var(--surface-subtle);
      --picker-shadow:
        0 14px 36px rgb(0 0 0 / 52%), 0 2px 10px rgb(0 0 0 / 36%);
      color-scheme: dark;
    }

    button.secondary:hover:not(:disabled),
    button.secondary:active:not(:disabled) {
      border-color: var(--accent-text);
      color: var(--accent-text);
    }
  }

  /* Forced colors remove shadows and color differences, so show the selected mode with system colors */
  @media (forced-colors: active) {
    .segment input:checked + .segment-face {
      forced-color-adjust: none;
      border-color: SelectedItem;
      color: SelectedItemText;
      background: SelectedItem;
      box-shadow: none;
    }

    .segment input:focus-visible + .segment-face {
      outline-color: Highlight;
    }
  }

  @media (prefers-reduced-motion: reduce) {
    select,
    input,
    button,
    .segment-face {
      transition-duration: 0.01ms;
    }

    .saved-row,
    .warning,
    .error {
      animation-duration: 0.01ms;
    }

    @supports (appearance: base-select) {
      select > button > :global(svg),
      ::picker(select),
      select option {
        transition: none;
      }
    }
  }
</style>
