import { mount, unmount, tick } from "svelte";
import Page from "../../src/routes/+page.svelte";
import RegionPage from "../../src/routes/region/+page.svelte";
import { applyHotkeyTarget, completeMockRecording, failMockStart, hotkeyStatus, idle, mock, reset, savedFile, startMockRecording } from "./tauri.mjs";
import { checkDiagnostics, checkSavedVideoPaths } from "./diagnostics.mjs";

// Control the page's real interval callbacks without waiting for wall-clock polls.
const timers = new Map();
let timerId = 0;
window.setInterval = (callback, delay) => {
  timers.set(++timerId, { callback, delay });
  return timerId;
};
window.clearInterval = (id) => timers.delete(id);
const settle = async () => { await tick(); await new Promise((r) => setTimeout(r, 0)); await tick(); };
const assert = (condition, message) => { if (!condition) throw new Error(message); };
const find = (selector) => document.querySelector(selector);
const alerts = () => [...document.querySelectorAll('[role="alert"]')].map((alert) => alert.textContent);
const gear = (language = "en") => find(language === "ja" ? 'button[aria-label="設定"]' : 'button[aria-label="Settings"]');
const click = async (element) => { assert(element, "Missing control"); element.focus(); element.click(); await settle(); };
const deferred = () => {
  let resolve, reject;
  const promise = new Promise((ok, fail) => { resolve = ok; reject = fail; });
  return { promise, resolve, reject };
};
const poll = async () => {
  const timer = [...timers.values()].find((t) => t.delay === 1000);
  assert(timer, "Status polling not installed");
  timer.callback();
  await settle();
};
const argsOf = (command) => mock.invocations.filter((c) => c.command === command).map((c) => c.args);
const same = (a, b) => JSON.stringify(a, Object.keys(a ?? {}).sort()) === JSON.stringify(b, Object.keys(b ?? {}).sort());
// The runner loads this page twice; the second pass forces Windows contrast themes.
const forced = matchMedia("(forced-colors: active)").matches;
const pixelRatio = Object.getOwnPropertyDescriptor(window, "devicePixelRatio");
Object.defineProperty(navigator, "platform", { configurable: true, get: () => mock.platform });
let component;
const results = [];
async function test(name, run, {
  view = Page, setup, ready = () => find(".record-button")?.disabled === false, forcedOnly = false,
} = {}) {
  // Existing tests run in the normal pass only; forced-colors tests run in the forced pass only.
  if (forced !== forcedOnly) return;
  try {
    reset();
    setup?.();
    component = mount(view, { target: find("#app") });
    await settle();
    assert(ready(), "Initialization did not finish");
    await run();
    results.push({ name, ok: true });
  } catch (error) {
    results.push({ name, ok: false, error: String(error.stack || error) });
  } finally {
    if (component) await unmount(component);
    component = undefined;
    await settle();
    if (timers.size) results.push({ name: `${name}: timer cleanup`, ok: false, error: "Intervals survived unmount" });
    timers.clear();
    if (pixelRatio) Object.defineProperty(window, "devicePixelRatio", pixelRatio);
    else delete window.devicePixelRatio;
    if (location.search) history.replaceState(null, "", location.pathname);
  }
}

for (const result of ["failure snapshot", "invoke rejection"]) {
  for (const focusInside of [true, false]) {
    await test(`start ${result} shows immediately with focus ${focusInside ? "inside settings" : "on caption"}`, async () => {
      const start = deferred();
      mock.handlers.set("start_recording", () => start.promise);
      await click(find(".record-button"));
      assert(!gear().disabled, "Navigation disabled during start");
      await click(gear());
      assert(find("fieldset.settings").disabled, "Settings enabled during start");
      const caption = find('button[aria-label="Minimize"]');
      if (!focusInside) caption.focus();
      if (result === "failure snapshot") start.resolve(failMockStart("Start failed"));
      else start.reject("Start failed");
      await settle();
      assert(find(".main-view"), "Start failure stayed hidden on settings");
      assert(same(alerts(), ["Start failed"]), "Start failure missing or duplicated");
      assert(document.activeElement === (focusInside ? gear() : caption), "Incorrect focus after start failure");
      await click(gear());
      await poll();
      assert(find(".settings-page"), "Repeated failure forced main page again");
    });
  }
}

await test("pre-start status response cannot undo successful start", async () => {
  const status = deferred();
  mock.handlers.set("recording_status", () => status.promise);
  await poll();
  await click(find(".record-button"));
  assert(find(".record-button").textContent.includes("Stop recording"), "Start did not reach recording");
  status.resolve({ ...idle });
  await settle();
  assert(find(".record-button").textContent.includes("Stop recording"), "Stale poll undid start");
});

await test("a backend failure matching an invoke rejection still returns from settings", async () => {
  mock.handlers.set("start_recording", () => Promise.reject("Start failed"));
  await click(find(".record-button"));
  assert(same(alerts(), ["Start failed"]), "Rejection missing");
  await click(gear());
  failMockStart("Start failed");
  await poll();
  assert(find(".main-view") && same(alerts(), ["Start failed"]), "A distinct failure was suppressed");
  assert(document.activeElement === gear(), "Failure did not restore navigation focus");
  await click(gear());
  await poll();
  assert(find(".settings-page"), "The same failure closed settings twice");
});

// Focus fixup for a control that became disabled runs when a frame is rendered.
const frame = () => new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r)));
const revealButton = () => [...document.querySelectorAll("button")].find((b) => b.textContent.trim() === "Open folder");

await test("starting a recording returns focus to the record button", async () => {
  const start = deferred();
  mock.handlers.set("start_recording", () => start.promise);
  await click(find(".record-button"));
  assert(find(".record-button").disabled, "Record button stayed enabled during start");
  await frame();
  assert(document.activeElement !== find(".record-button"), "Focus was not lost during start");
  start.resolve(startMockRecording());
  await settle();
  assert(find(".record-button").textContent.includes("Stop recording"), "Start did not reach recording");
  assert(document.activeElement === find(".record-button"), "Start lost keyboard focus");
});

await test("stopping a recording returns focus to the record button", async () => {
  await click(find(".record-button"));
  assert(find(".record-button").textContent.includes("Stop recording"), "Start did not reach recording");
  const stop = deferred();
  mock.handlers.set("stop_recording", () => stop.promise);
  await click(find(".record-button"));
  assert(find(".record-button").disabled, "Record button stayed enabled during stop");
  assert(![...timers.values()].some((timer) => timer.delay === 250), "Elapsed time kept advancing during stop");
  await frame();
  assert(document.activeElement !== find(".record-button"), "Focus was not lost during stop");
  stop.resolve(completeMockRecording({ saved_path: savedFile }));
  await settle();
  assert(find(".record-button").textContent.includes("Start recording"), "Stop did not leave recording");
  assert(document.activeElement === find(".record-button"), "Stop lost keyboard focus");
});

for (const lastPollRecording of [false, true]) {
  await test(`an external stop shows processing with a ${lastPollRecording ? "recording" : "idle"} snapshot`, async () => {
    const idleSnapshot = mock.status;
    const button = find(".record-button");
    await click(button);
    if (lastPollRecording) await poll();
    assert(find(".elapsed") && find(".hotkey-hint")?.textContent.includes("to stop"), "Recording controls missing");

    const snapshot = lastPollRecording ? mock.status : idleSnapshot;
    mock.handlers.set("recording_status", () => ({ ...snapshot, finalizing: true }));
    await poll();
    assert(button.disabled && button.textContent.trim() === "Processing…", "External stop did not show processing");
    assert(find('[role="status"]').textContent.trim() === "Processing…", "Still announcing recording");
    assert(!find(".elapsed") && ![...timers.values()].some((timer) => timer.delay === 250),
      "Elapsed time kept advancing during processing");
    assert(!find(".hotkey-hint") && !find(".saved"), "Processing showed a stop hint or a saved result");

    mock.handlers.delete("recording_status");
    completeMockRecording({ saved_path: savedFile, saved_by_hotkey: true });
    await poll();
    assert(!button.disabled && button.textContent.includes("Start recording") && find(".saved")?.textContent.includes(savedFile),
      "The finalized recording did not show its result");
  });
}

await test("a finalization of a recording the window never saw shows processing", async () => {
  const button = find(".record-button");
  startMockRecording();
  const result = completeMockRecording({ saved_path: savedFile, saved_by_hotkey: true });
  mock.handlers.set("recording_status", () => ({ ...idle, finalizing: true }));
  await poll();
  assert(button.disabled && button.textContent.trim() === "Processing…", "An unseen finalization did not show processing");
  assert(!find(".elapsed") && !find(".hotkey-hint") && !find(".saved"), "Processing showed a timer, a hint or a result");

  mock.handlers.delete("recording_status");
  assert(same(mock.status, result), "The mock lost the finished recording");
  await poll();
  assert(!button.disabled && button.textContent.includes("Start recording") && find(".saved")?.textContent.includes(savedFile),
    "The finalized recording did not show its result");
});

await test("a status reply without finalizing keeps the recording display active", async () => {
  const button = find(".record-button");
  await click(button);
  mock.handlers.set("recording_status", () => ({ ...mock.status, elapsed_ms: 6100 }));
  await poll();
  assert(!button.disabled && button.textContent.includes("Stop recording"), "A reply without finalizing disabled Stop");
  assert(find(".elapsed")?.textContent === "00:06" && [...timers.values()].some((timer) => timer.delay === 250),
    "A reply without finalizing stopped the elapsed timer");
  assert(find(".hotkey-hint")?.textContent.trim() === "Ctrl+Shift+F9 to stop", "The stop hint disappeared");
});

await test("a stale Stop shows the successor before the next poll and the next Stop saves it", async () => {
  const button = find(".record-button");
  await click(button);
  const firstSerial = mock.status.session_serial;
  completeMockRecording({ saved_path: "C:\\Videos\\first.mp4" });
  startMockRecording();
  const secondSerial = mock.status.session_serial;
  mock.status = {
    ...mock.status, from_cli: true, elapsed_ms: 4100,
    settings: {
      codec: "hevc", fps: 30, video_bitrate_kbps: 5000, audio_bitrate_kbps: null,
      with_audio: false, with_cursor: true, with_input_log: false,
    },
  };
  const statusRequests = argsOf("recording_status").length;

  await click(button);
  assert(argsOf("stop_recording")[0].sessionSerial === firstSerial, "Stop did not identify the displayed recording");
  assert(mock.status.recording && button.textContent.includes("Stop recording"), "Stop ended the successor");
  assert(find(".target-label").textContent.includes("Target for the next recording"), "Successor was not shown");
  assert(find(".recording").textContent.includes("00:04"), "Successor elapsed time was not shown");
  assert(find(".summary").textContent.includes("5000 kbps"), "Successor settings were not shown");
  assert(!find(".saved") && !find('[role="alert"]'), "Stale Stop reported a result");
  assert(document.activeElement === button, "Stale Stop lost focus");

  await click(button);
  assert(argsOf("stop_recording")[1].sessionSerial === secondSerial, "Second Stop did not identify the successor");
  assert(find(".saved")?.textContent.includes(savedFile), "Successor's saved path missing");
  assert(!mock.status.recording && button.textContent.includes("Start recording"), "Successor did not stop");
  assert(argsOf("recording_status").length === statusRequests, "Stop needed another status request");
});

for (const [cause, flags] of [
  ["hotkey", { saved_by_hotkey: true }],
  ["time limit", { stopped_by_time_limit: true }],
]) {
  await test(`Stop preserves an earlier ${cause} completion of the displayed recording`, async () => {
    await click(find(".record-button"));
    completeMockRecording({ saved_path: savedFile, ...flags });
    const completed = mock.status;
    await click(find(".record-button"));
    assert(mock.status === completed, "Stop changed the retained result");
    assert(find(".saved")?.textContent.toLowerCase().includes(cause), "Stop lost the completion cause");
  });
}

await test("a successful stop returns from settings to show the result just once", async () => {
  await click(find(".record-button"));
  const stop = deferred();
  mock.handlers.set("stop_recording", () => stop.promise);
  await click(find(".record-button"));
  await click(gear());
  stop.resolve(completeMockRecording({ saved_path: savedFile }));
  await settle();
  assert(find(".saved")?.textContent.includes(savedFile), "Saved path missing on return");
  assert(document.activeElement === gear(), "Stop did not restore navigation focus");
  await click(gear());
  await poll();
  assert(find(".settings-page"), "A retained save closed settings again");
  assert(!mock.acknowledgedFailureSerials.length, "A successful recording was acknowledged as a failure");
}, { setup: () => { mock.status.failure_serial = 1; } });

await test("a stop result preserves focus deliberately moved to the caption", async () => {
  await click(find(".record-button"));
  const stop = deferred();
  mock.handlers.set("stop_recording", () => stop.promise);
  await click(find(".record-button"));
  await click(gear());
  const caption = find('button[aria-label="Minimize"]');
  caption.focus();
  stop.resolve(completeMockRecording({ saved_path: savedFile }));
  await settle();
  assert(find(".saved") && document.activeElement === caption, "Stop stole caption focus");
});

await test("a failed stop returns from settings to show the recording error", async () => {
  await click(find(".record-button"));
  const stop = deferred();
  mock.handlers.set("stop_recording", () => stop.promise);
  await click(find(".record-button"));
  await click(gear());
  assert(find(".settings-page"), "Settings could not open during stop");
  const error = "Recording failed: Device removed";
  stop.resolve(completeMockRecording({ error }));
  await settle();
  assert(find(".main-view"), "Stop error was hidden in settings");
  assert(find('[role="alert"]')?.textContent === error, "Stop error missing");
  assert(document.activeElement === gear(), "Stop error did not restore navigation focus");
  const failureSerial = mock.status.failure_serial;
  assert(same(mock.acknowledgedFailureSerials, [failureSerial]), "Stop did not acknowledge the displayed failure");
  await poll();
  assert(same(mock.acknowledgedFailureSerials, [failureSerial]), "A retained failure was acknowledged again");

  const revisedError = "Recording failed: Device disconnected";
  mock.status = { ...mock.status, error: revisedError };
  await poll();
  assert(same(alerts(), [revisedError]), "The changed error was not shown");
  assert(same(mock.acknowledgedFailureSerials, [failureSerial]), "Changed error text caused a second acknowledgement");
});

await test("a hidden recording failure waits for the window to be visible before acknowledgement", async () => {
  await click(find(".record-button"));
  Object.defineProperty(document, "hidden", { configurable: true, value: true });
  try {
    const failed = completeMockRecording({ error: "Recording failed: Device removed" });
    await poll();
    assert(alerts().includes(failed.error), "The recording failure never reached the page");
    assert(!mock.acknowledgedFailureSerials.length, "A hidden failure was acknowledged");
    delete document.hidden;
    document.dispatchEvent(new Event("visibilitychange"));
    await settle();
    assert(same(mock.acknowledgedFailureSerials, [failed.failure_serial]), "Showing the failure did not acknowledge it");
    await poll();
    assert(mock.acknowledgedFailureSerials.length === 1, "A later poll repeated the acknowledgement");
  } finally {
    delete document.hidden;
  }
});

await test("a discarded poll does not acknowledge a recording failure before Stop shows it", async () => {
  await click(find(".record-button"));
  const status = deferred();
  mock.handlers.set("recording_status", () => status.promise);
  await poll();

  const stop = deferred();
  mock.handlers.set("stop_recording", () => stop.promise);
  await click(find(".record-button"));
  const error = "Recording failed: Device removed";
  const failed = completeMockRecording({ error });
  status.resolve(failed);
  await settle();
  assert(!alerts().length, "A discarded poll showed a failure during Stop");
  assert(!mock.acknowledgedFailureSerials.length, "A discarded poll acknowledged a failure");

  stop.resolve(failed);
  await settle();
  assert(same(alerts(), [error]), "Stop did not show the failure");
  assert(same(mock.acknowledgedFailureSerials, [failed.failure_serial]), "Stop did not acknowledge the displayed failure");
});

await test("a rejected stop keeps the recording stoppable and resumes its timer", async () => {
  await click(find(".record-button"));
  const stop = deferred();
  mock.handlers.set("stop_recording", () => stop.promise);
  await click(find(".record-button"));
  await click(gear());
  stop.reject("Could not send Stop");
  await settle();
  assert(find('[role="alert"]')?.textContent === "Could not send Stop", "Stop rejection hidden");
  assert(document.activeElement === gear(), "Rejection did not restore navigation focus");
  mock.status.elapsed_ms = 6100;
  await poll();
  assert(find(".record-button").textContent.includes("Stop recording"), "Stop rejection ended the recording");
  assert(find(".elapsed").textContent === "00:06" && [...timers.values()].some((timer) => timer.delay === 250),
    "The recording timer did not resume");
  assert(find('[role="alert"]')?.textContent === "Could not send Stop", "Poll hid the rejection");
  mock.handlers.delete("stop_recording");
  await click(find(".record-button"));
  assert(find(".saved")?.textContent.includes(savedFile), "Stop retry did not save");
});

await test("window list refresh returns focus to the refresh button", async () => {
  await click(find('input[name="capture-mode"][value="window"]'));
  const refresh = deferred();
  mock.handlers.set("list_windows", () => refresh.promise);
  const button = find('button[aria-label="Refresh window list"]');
  await click(button);
  assert(find("fieldset.target").disabled, "Refresh did not disable the target controls");
  await frame();
  assert(document.activeElement !== button, "Focus was not lost during refresh");
  refresh.resolve([{ hwnd: 42, title: "Window" }]);
  await settle();
  assert(!find("fieldset.target").disabled, "Refresh did not finish");
  assert(document.activeElement === find('button[aria-label="Refresh window list"]'), "Refresh lost keyboard focus");
});

await test("refresh restores focus after an external recording finishes", async () => {
  const list = deferred();
  mock.handlers.set("list_monitors", () => list.promise);
  const refresh = find('button[aria-label="Refresh monitor list"]');
  await click(refresh);
  await frame();
  assert(document.activeElement === document.body, "Refresh did not lose focus during loading");
  startMockRecording();
  completeMockRecording({ saved_path: savedFile, from_cli: true });
  await poll();
  list.resolve([{ index: 1, name: "Monitor", width: 1920, height: 1080 }]);
  await settle();
  assert(find(".saved")?.textContent.includes(savedFile) && document.activeElement === refresh,
    "Refresh lost the external result or keyboard focus");
});

for (const listFirst of [true, false]) {
  await test(`an external recording stays stoppable when ${listFirst ? "the list" : "Stop"} finishes first`, async () => {
    const list = deferred();
    const stop = deferred();
    mock.handlers.set("list_monitors", () => list.promise);
    mock.handlers.set("stop_recording", () => stop.promise);
    const button = find(".record-button");
    await click(find('button[aria-label="Refresh monitor list"]'));
    assert(button.disabled, "A new recording is available during refresh");
    mock.status = { ...startMockRecording(), from_cli: true, elapsed_ms: 6200 };
    await poll();
    assert(!button.disabled && button.textContent.includes("Stop recording"), "Refresh hid Stop");
    assert(find(".elapsed")?.textContent === "00:06", "Refresh hid the elapsed time");
    await click(button);
    await click(button);
    await frame();
    assert(button.disabled && argsOf("stop_recording").length === 1 &&
      argsOf("stop_recording")[0].sessionSerial === mock.status.session_serial, "Stop was repeated or targeted the wrong session");

    const error = "Recording failed: Device removed";
    const listError = "Refresh failed";
    if (listFirst) {
      list.reject(listError);
      await settle();
      assert(button.disabled && document.activeElement === document.body, "Refresh enabled Stop or moved focus");
    }
    stop.resolve(completeMockRecording({ error }));
    await settle();
    if (!listFirst) {
      assert(button.disabled && document.activeElement === gear(), "Stop allowed Start or lost focus while the list was busy");
      list.reject(listError);
      await settle();
    }
    assert(same(alerts(), [error, listError]), "One of the failures was hidden");
    assert(document.activeElement === (listFirst ? button : gear()), "The completed requests moved focus");
    assert(!button.disabled, "Start stayed locked after the two operations");
  }, { setup: () => { mock.settings.hotkey_enabled = false; } });
}

{
  const list = deferred();
  const status = deferred();
  await test("startup can stop a CLI capture and still report a list failure", async () => {
    const button = find(".record-button");
    mock.status = { ...startMockRecording(), from_cli: true };
    status.resolve(mock.status);
    await settle();
    assert(!button.disabled && button.textContent.includes("Stop recording"), "Startup list hid Stop");
    await click(button);
    assert(find(".saved")?.textContent.includes(savedFile) && button.disabled, "Stop did not save or allowed Start before the list");
    list.reject("Initial monitor list failed");
    await settle();
    assert(find(".saved")?.textContent.includes(savedFile) && same(alerts(), ["Initial monitor list failed"]),
      "Startup lost the result or list error");
    mock.handlers.delete("list_monitors");
    await click(find('button[aria-label="Refresh monitor list"]'));
    assert(!button.disabled && !alerts().length, "Successful refresh did not clear the initial list error");
  }, {
    setup: () => {
      mock.handlers.set("list_monitors", () => list.promise);
      mock.handlers.set("recording_status", () => status.promise);
    },
    ready: () => mock.calls.includes("list_monitors"),
  });
}

{
  const list = deferred();
  await test("the monitor list says that it is empty only after the first answer", async () => {
    assert(!find("#monitor").textContent.includes("No monitors found"), "The empty list was reported before the answer");
    list.resolve([]);
    await settle();
    assert(find("#monitor").textContent.includes("No monitors found"), "The empty list was not reported");
  }, {
    setup: () => mock.handlers.set("list_monitors", () => list.promise),
    ready: () => mock.calls.includes("list_monitors"),
  });
}

{
  const status = deferred();
  await test("startup waits for its single status request before allowing Start", async () => {
    const button = find(".record-button");
    assert(button.disabled, "The lists enabled Start before the first status response");
    await poll();
    assert(argsOf("recording_status").length === 1, "Polling duplicated the initial status request");
    status.resolve({ ...idle });
    await settle();
    assert(!button.disabled, "Start stayed locked after the initial status response");
  }, {
    setup: () => mock.handlers.set("recording_status", () => status.promise),
    ready: () => mock.calls.includes("list_windows"),
  });
}

await test("a pending folder reveal leaves the next recording usable", async () => {
  const record = find(".record-button");
  await click(record);
  await click(record);
  const reveal = deferred();
  mock.handlers.set("reveal_in_folder", () => reveal.promise);
  await click(revealButton());
  assert(revealButton().disabled && !record.disabled, "Opening a folder blocked recording");
  await click(record);
  await click(record);
  assert(!revealButton().disabled, "A previous reveal blocked the new result");
  reveal.reject("Could not open the save folder: denied");
  await settle();
  assert(!alerts().length && document.activeElement === record, "An old reveal interfered with the next recording");
});

await test("a pending reveal leaves focus restoration to an ongoing refresh", async () => {
  await click(find(".record-button"));
  await click(find(".record-button"));
  const reveal = deferred();
  const refresh = deferred();
  mock.handlers.set("reveal_in_folder", () => reveal.promise);
  mock.handlers.set("list_monitors", () => refresh.promise);
  await click(revealButton());
  const button = find(".refresh");
  await click(button);
  await frame();
  assert(button.matches(":disabled"), "Refresh was not pending");
  reveal.resolve();
  await settle();
  refresh.resolve([{ index: 1, name: "Screen", width: 1920, height: 1080, primary: true }]);
  await settle();
  assert(document.activeElement === button, "A late reveal stole refresh focus");
});

await test("revealing the saved file returns focus to the reveal button", async () => {
  await click(find(".record-button"));
  await click(find(".record-button"));
  assert(revealButton(), "Saved file row missing");
  const reveal = deferred();
  mock.handlers.set("reveal_in_folder", () => reveal.promise);
  await click(revealButton());
  assert(revealButton().disabled, "Reveal button stayed enabled during reveal");
  await frame();
  assert(document.activeElement !== revealButton(), "Focus was not lost during reveal");
  reveal.resolve();
  await settle();
  assert(document.activeElement === revealButton(), "Reveal lost keyboard focus");
});

for (const viaStop of [true, false]) {
  await test(`a late reveal leaves focus on ${viaStop ? "Record after Stop" : "Settings after an external save"}`, async () => {
    const button = find(".record-button");
    await click(button);
    await click(button);
    const reveal = deferred();
    mock.handlers.set("reveal_in_folder", () => reveal.promise);
    const original = revealButton();
    await click(original);
    await frame();
    assert(document.activeElement === document.body, "Reveal did not lose focus");

    mock.status = { ...startMockRecording(), from_cli: true };
    await poll();
    assert(!original.isConnected, "The new recording did not remove the original reveal button");
    const path = viaStop ? savedFile : savedFile + ".mp4";
    if (viaStop) {
      const stop = deferred();
      mock.handlers.set("stop_recording", () => stop.promise);
      await click(button);
      await frame();
      assert(document.activeElement === document.body, "Stop did not lose focus");
      reveal.reject("Could not open the save folder: denied");
      stop.resolve(completeMockRecording({ saved_path: path }));
    } else {
      completeMockRecording({ saved_path: path });
      await poll();
      reveal.reject("Could not open the save folder: denied");
    }
    await settle();
    assert(find(".saved")?.title === path && !alerts().length, "An older reveal changed the result or reported its failure");
    assert(document.activeElement === (viaStop ? button : gear()), "An older reveal lost or stole focus");
  });
}

for (const [platform, path, note] of [
  ["Windows", "C:\\Videos\\out.mkv", " / Audio left as WAV: C:\\Videos\\out.mkv.audio.tmp.wav"],
  ["Linux", "/home/user/a / b/out.mp4", ""],
]) {
  await test(`a video saved despite an error can be revealed on ${platform}`, async () => {
    const error = `Recording failed: Device removed / Video saved: ${path}${note}`;
    const alert = () => find('[role="alert"]')?.textContent;
    await click(find(".record-button"));
    mock.handlers.set("stop_recording", () => completeMockRecording({ error }));
    await click(find(".record-button"));
    assert(alert() === error && revealButton(), "Stop result did not report the recording error");
    await poll();
    assert(alert() === error && revealButton(), "Error or folder action missing");
    mock.handlers.set("list_monitors", () => Promise.reject("Refresh failed"));
    await click(find('button[aria-label="Refresh monitor list"]'));
    assert(same(alerts(), [error, "Refresh failed"]) && revealButton(), "Failed refresh removed the recovery result");
    const reveal = deferred();
    mock.handlers.set("reveal_in_folder", () => reveal.promise);
    await click(revealButton());
    assert(argsOf("reveal_in_folder")[0].path === path, `Wrong path: ${argsOf("reveal_in_folder")[0].path}`);
    assert(alert() === error && revealButton().disabled, "Error vanished or button stayed enabled during reveal");
    await frame();
    reveal.reject("Could not open the save folder: denied");
    await settle();
    assert(same(alerts(), [error, "Refresh failed", "Could not open the save folder: denied"]),
      `Reveal failure replaced the error: ${alerts()}`);
    assert(document.activeElement === revealButton(), "Reveal lost keyboard focus");
    mock.handlers.set("reveal_in_folder", () => {});
    await click(revealButton());
    assert(argsOf("reveal_in_folder")[1].path === path && same(alerts(), [error, "Refresh failed"]),
      "Retry lost the result or retained its reveal error");
  });
}

await test("an error without a saved video offers no folder action", async () => {
  const error = "Recording failed: Device removed / Temporary files kept: C:\\Videos\\out.mkv.video.tmp.mkv";
  mock.status = { ...idle, error, failure_serial: 1 };
  await poll();
  assert(find('[role="alert"]')?.textContent === error && !revealButton(), "Folder action offered for temporary files");
});

const audioStartupFailure = "Recording failed: Could not start recording: Could not start loopback audio: device removed";
for (const [recovery, error] of [
  ["saved video", `${audioStartupFailure} / Video saved: ${savedFile}`],
  ["temporary files", "Recording failed: Encoder stopped / Temporary files kept: C:\\Videos\\out.mkv.video.tmp.mkv"],
  ["reserved output", `${audioStartupFailure} / Failed to finalize the MP4: disk full / Output reserved. Check the file and retry with another name: ${savedFile}`],
]) {
  await test(`a startup failure with ${recovery} survives refresh until a new attempt fails`, async () => {
    mock.handlers.set("start_recording", () => failMockStart(error));
    await click(find(".record-button"));
    assert(same(alerts(), [error]), "Startup recovery result missing");
    assert(Boolean(revealButton()) === (recovery === "saved video"), "Wrong recovery action");

    mock.handlers.set("list_monitors", () => Promise.reject("Refresh failed"));
    await click(find('button[aria-label="Refresh monitor list"]'));
    assert(same(alerts(), [error, "Refresh failed"]), "Refresh hid the startup recovery result");
    await poll();
    assert(same(alerts(), [error, "Refresh failed"]), "A repeated snapshot changed the alerts");

    mock.handlers.set("start_recording", () => failMockStart("Target unavailable"));
    await click(find(".record-button"));
    assert(same(alerts(), ["Target unavailable"]) && !revealButton(), "Old recovery survived a new failed start");
  });
}

for (const [previous, result] of [
  ["saved recording", { saved_path: savedFile }],
  ["failed recording with a saved video", { error: `Recording failed: Device removed / Video saved: ${savedFile}` }],
]) {
  await test(`a confirmation timeout keeps the ${previous} available`, async () => {
    startMockRecording();
    completeMockRecording(result);
    await poll();
    const timeout = "Recording did not start because the app did not respond in time. Press the hotkey again";
    const expected = result.error ? [result.error, timeout] : [timeout];
    const acknowledgements = [...mock.acknowledgedFailureSerials];
    for (const request of [1, 2]) {
      const recovery = find('.error-row [role="alert"]');
      mock.status = { ...mock.status, failed_confirmation: request, confirmation_error: timeout };
      await poll();
      assert(revealButton() && same(alerts(), expected), "Timeout replaced the previous result");
      if (request === 1 && result.error) {
        assert(recovery && recovery === find('.error-row [role="alert"]'), "Timeout reannounced the previous failure");
      }
      await click(gear());
      await poll();
      assert(find(".settings-page"), "A repeated timeout interrupted settings");
    }
    assert(same(mock.acknowledgedFailureSerials, acknowledgements), "A timeout acknowledged the old failure again");
    await click(gear());
    await click(revealButton());
    assert(argsOf("reveal_in_folder")[0]?.path === savedFile, "Wrong folder after timeout");
    startMockRecording();
    await poll();
    assert(!alerts().length && !revealButton(), "Previous result survived a new recording");
  });

  await test(`an unchanged status restores the ${previous} after a rejected Start`, async () => {
    startMockRecording();
    completeMockRecording(result);
    const status = mock.status;
    await poll();
    assert(revealButton(), "Previous recording result missing");

    const start = deferred();
    const rejection = "Start request lost";
    mock.handlers.set("start_recording", () => start.promise);
    await click(find(".record-button"));
    assert(!revealButton() && !alerts().length, "Previous result stayed visible during Start");
    start.reject(rejection);
    await settle();
    assert(mock.status === status && same(alerts(), [rejection]) && !revealButton(), "Rejection changed the backend result");

    await click(gear());
    const settingsFocus = document.activeElement;
    await poll();
    assert(find(".settings-page") && document.activeElement === settingsFocus, "An unchanged result interrupted settings");
    await click(gear());
    const expected = result.error ? [result.error, rejection] : [rejection];
    assert(revealButton() && same(alerts(), expected), "The recording result or Start rejection was lost");

    const caption = find('button[aria-label="Minimize"]');
    caption.focus();
    const originalAlerts = [...document.querySelectorAll('[role="alert"]')];
    await poll();
    const currentAlerts = [...document.querySelectorAll('[role="alert"]')];
    assert(document.activeElement === caption && same(alerts(), expected) &&
      currentAlerts.every((alert, index) => alert === originalAlerts[index]), "A repeated poll reannounced the result or moved focus");

    const hotkeyError = "Select a recording target before using the hotkey";
    failMockStart(hotkeyError);
    await poll();
    assert(!revealButton() && same(alerts(), [hotkeyError]), "A new hotkey failure did not replace the old result and rejection");
  });
}

await test("record button leaves focus alone when the user moved it during start", async () => {
  const start = deferred();
  mock.handlers.set("start_recording", () => start.promise);
  await click(find(".record-button"));
  const caption = find('button[aria-label="Minimize"]');
  caption.focus();
  start.resolve(startMockRecording());
  await settle();
  assert(find(".record-button").textContent.includes("Stop recording"), "Start did not reach recording");
  assert(document.activeElement === caption, "Start stole deliberately moved focus");
});

const announcers = () => [...document.querySelectorAll('[role="status"]')];
const announcer = () => announcers()[0];
const announced = () => announcer()?.textContent.trim();
const squash = (text) => text.replace(/\s+/g, " ").trim();

const countdownTimer = () => [...timers.values()].find((timer) => timer.delay === 100);

await test("the optional countdown starts once after three seconds and never delays stop", async () => {
  await click(gear());
  assert(!find("#start-countdown").checked, "Countdown is on by default");
  await click(find("#start-countdown"));
  assert(mock.settings.start_countdown, "Countdown was not saved");
  await click(gear());
  const button = find(".record-button");
  assert(button.textContent.includes("Start in 3s"), "Start button hides the delay");
  let now = 0;
  Object.defineProperty(performance, "now", { configurable: true, value: () => now });
  try {
    await click(button);
    assert(announced() === "Starting in 3s" && find(".target").disabled, "Countdown did not lock the target");
    const timer = countdownTimer();
    for (const time of [1000, 2999]) {
      now = time;
      timer.callback();
      await settle();
      assert(!argsOf("start_recording").length, "Started too early");
      assert(announced() === (time === 1000 ? "Starting in 2s" : "Starting in 1s"), "Incorrect remaining time");
    }
    now = 3000;
    timer.callback();
    timer.callback();
    await settle();
    assert(argsOf("start_recording").length === 1 && !countdownTimer(), "Countdown did not start exactly once");
    await click(button);
    assert(mock.calls.includes("stop_recording") && !countdownTimer(), "Stop was delayed");
  } finally {
    delete performance.now;
  }
});

for (const action of ["button", "Escape", "settings", "external start"]) {
  await test(`countdown is cancelled by ${action}`, async () => {
    const button = find(".record-button");
    await click(button);
    assert(button.textContent.includes("Cancel") && countdownTimer(), "Cancel unavailable");
    if (action === "button") await click(button);
    if (action === "Escape") window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" }));
    if (action === "settings") await click(gear());
    if (action === "external start") {
      mock.status = { ...idle, recording: true };
      await poll();
      assert(button.textContent.includes("Stop recording"), "External recording cannot be stopped");
    }
    await settle();
    assert(!countdownTimer() && !argsOf("start_recording").length, "Pending start survived cancellation");
  }, { setup: () => { mock.settings.start_countdown = true; } });
}

// A keyboard or scripted click has detail 0; the clicks of a double-click have 1 and 2.
async function doubleClick(element) {
  for (const detail of [1, 2]) {
    element.dispatchEvent(new MouseEvent("click", { bubbles: true, detail }));
    await settle();
  }
}

await test("a double-click on the record button starts and stops once", async () => {
  const button = find(".record-button");
  await doubleClick(button);
  assert(mock.status.recording && !argsOf("stop_recording").length, "The second click of Start stopped the recording");
  await doubleClick(button);
  assert(!mock.status.recording && argsOf("start_recording").length === 1, "The second click of Stop started a recording");
});

await test("a double-click on the record button keeps the countdown it started", async () => {
  await doubleClick(find(".record-button"));
  assert(countdownTimer(), "The second click cancelled the countdown");
}, { setup: () => { mock.settings.start_countdown = true; } });

// Press the record button, then run the countdown past its deadline.
async function expireCountdown(beforeExpiry = () => {}) {
  let now = 0;
  Object.defineProperty(performance, "now", { configurable: true, value: () => now });
  try {
    await click(find(".record-button"));
    beforeExpiry();
    now = 3000;
    countdownTimer().callback();
    await settle();
  } finally {
    delete performance.now;
  }
}
const withCountdown = { setup: () => { mock.settings.start_countdown = true; } };

for (const [result, status, visible] of [
  ["was saved", { saved_path: savedFile }, () => find(".saved")?.textContent.includes(savedFile)],
  ["failed", { error: "Capture failed", failure_serial: 1 }, () => find('[role="alert"]')?.textContent === "Capture failed"],
  ["is still running", { recording: true }, () => find(".record-button").textContent.includes("Stop recording")],
]) {
  await test(`an expired countdown does not start when an unseen recording ${result}`, async () => {
    mock.status = { ...idle, ...status };
    await expireCountdown();
    assert(!argsOf("start_recording").length, "A second recording started");
    assert(!countdownTimer() && !find(".record-button").textContent.includes("Cancel"), "Countdown is still pending");
    assert(visible(), "The other recording's result is hidden");
  }, withCountdown);
}

await test("an expired countdown starts when the last result was already shown", async () => {
  mock.status = { ...idle, saved_path: savedFile };
  await poll();
  assert(announced().includes(savedFile), "The previous saved result was missing");
  const start = deferred();
  mock.handlers.set("start_recording", () => start.promise);
  await expireCountdown();
  assert(argsOf("start_recording").length === 1, "The requested recording did not start");
  assert(!announced().includes(savedFile) && !find(".saved"), "The committed start brought back an old save");
  start.resolve(startMockRecording());
  await settle();
}, withCountdown);

await test("a new failure with the same text cancels the countdown and creates a fresh alert", async () => {
  failMockStart("Capture failed");
  await poll();
  const previous = find('[role="alert"]');
  failMockStart("Capture failed");
  await expireCountdown();
  const current = find('[role="alert"]');
  assert(!argsOf("start_recording").length && !countdownTimer(), "A new failure did not cancel the countdown");
  assert(current?.textContent === "Capture failed" && current !== previous, "No new alert for the repeated text");
  assert(document.activeElement === find(".record-button"), "The failure moved focus away from Record");
  await poll();
  assert(find('[role="alert"]') === current, "An unchanged snapshot announced the failure again");
}, withCountdown);

await test("a new recording saved to the same path cancels a countdown", async () => {
  startMockRecording();
  completeMockRecording({ saved_path: savedFile });
  await poll();
  startMockRecording();
  completeMockRecording({ saved_path: savedFile, stopped_by_time_limit: true });
  await expireCountdown();
  assert(!argsOf("start_recording").length && !countdownTimer(), "Reusing a path hid the new completion");
  assert(find(".saved")?.textContent.includes("time limit"), "New completion cause was not shown");
}, withCountdown);

for (const change of ["save", "failure", "confirmation timeout"]) {
  await test(`a ${change} between the countdown status and Start prevents capture`, async () => {
    const { session_serial, failure_serial, failed_confirmation } = mock.status;
    const revision = { session_serial, failure_serial, failed_confirmation };
    mock.handlers.set("start_recording", ({ expected }) => {
      if (change === "save") {
        startMockRecording();
        completeMockRecording({ saved_path: savedFile });
      } else if (change === "confirmation timeout") {
        mock.status = { ...mock.status, failed_confirmation: 8, confirmation_error: "Capture failed" };
      } else {
        mock.status = { ...mock.status, error: "Capture failed", failure_serial: revision.failure_serial + 1 };
      }
      return startMockRecording(expected);
    });
    const statusRequests = argsOf("recording_status").length;
    await expireCountdown();
    assert(same(argsOf("start_recording")[0]?.expected, revision), "Start did not carry the observed revision");
    assert(!mock.status.recording && find(".record-button").textContent.includes("Start in 3s"),
      "The delayed capture started after the state changed");
    assert(change === "save"
      ? find(".saved")?.textContent.includes(savedFile)
      : find('[role="alert"]')?.textContent === "Capture failed", "Latest result missing");
    assert(argsOf("recording_status").length === statusRequests + 1, "Start needed a second status request");
  }, withCountdown);
}

await test("a failed status check at countdown expiry reports that recording did not start", async () => {
  mock.handlers.set("recording_status", () => Promise.reject("Polling failed"));
  await poll();
  mock.handlers.set("recording_status", () => Promise.reject("IPC failed"));
  await expireCountdown();
  assert(!argsOf("start_recording").length, "Recording started without a status");
  assert(same(alerts(), ["Could not start recording: IPC failed", "Could not get recording status: Polling failed"]),
    "The lost start or earlier polling failure was not reported");
  mock.handlers.delete("recording_status");
  await poll();
  assert(same(alerts(), ["Could not start recording: IPC failed"]), "A recovered status kept the polling failure or hid the lost start");
  assert(find(".record-button").textContent.includes("Start in 3s"), "The start cannot be retried");
}, withCountdown);

for (const input of ["mouse", "Space"]) {
  await test(`holding Cancel with ${input} across the final countdown check`, async () => {
    const status = deferred();
    mock.handlers.set("recording_status", () => status.promise);
    const button = find(".record-button");
    await expireCountdown(() => {
      if (input === "Space") keyEvent(button, "keydown", " ");
      else button.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true }));
    });
    if (input === "Space") {
      if (!keyEvent(button, "keyup", " ").defaultPrevented) button.click();
    } else {
      button.dispatchEvent(new MouseEvent("click", { bubbles: true, detail: 1 }));
    }
    status.resolve({ ...idle });
    await settle();
    assert(!argsOf("start_recording").length && button.textContent.includes("Start in 3s"), "Cancel was ignored");
  }, withCountdown);
}

for (const action of ["button", "Escape", "settings"]) {
  await test(`${action} still cancels while an expired countdown checks the status`, async () => {
    const status = deferred();
    mock.handlers.set("recording_status", () => status.promise);
    await expireCountdown();
    const button = find(".record-button");
    assert(button.textContent.includes("Cancel") && !argsOf("start_recording").length, "Started before the status arrived");
    if (action === "button") await click(button);
    if (action === "Escape") window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" }));
    if (action === "settings") await click(gear());
    status.resolve({ ...idle });
    await settle();
    assert(!argsOf("start_recording").length, "Cancelled countdown started a recording");
  }, withCountdown);
}

await test("a poll sent before the countdown expired cannot replace the newer result", async () => {
  const stale = deferred();
  mock.handlers.set("recording_status", () => stale.promise);
  await poll();
  const newer = "C:\\Videos\\newer.mp4";
  mock.handlers.set("recording_status", () => ({ ...idle, saved_path: newer }));
  await expireCountdown();
  assert(find(".saved")?.textContent.includes(newer), "The newer result is hidden");
  stale.resolve({ ...idle, saved_path: savedFile });
  await settle();
  assert(find(".saved")?.textContent.includes(newer), "A stale poll replaced the newer result");
  assert(!argsOf("start_recording").length && !countdownTimer(), "A recording started or is still pending");
}, withCountdown);

await test("Japanese countdown fits the minimum window and cleans up on unmount", () =>
  atAppSize(320, 200, async (app) => {
    const button = find(".record-button");
    assert(button.textContent.includes("3秒後に録画開始") && button.scrollWidth <= button.clientWidth, "Delay label clipped");
    await click(button);
    assert(announced() === "録画開始まで 3 秒", "Countdown not localized");
    visibleBox(button, app.getBoundingClientRect(), "Cancel countdown");
  }), { setup: () => { mock.settings.language = "ja"; mock.settings.start_countdown = true; } });

await test("persistent status announcers for recording and update exist outside the main view and start empty", async () => {
  assert(announcers().length === 2, `Expected two status regions, found ${announcers().length}`);
  for (const region of announcers()) {
    assert(!region.closest("main"), "Announcer lives inside the switched content");
    assert(find(".app").contains(region), "Announcer is outside the app");
    assert(region.textContent === "", `Announcer not empty: ${region.textContent}`);
  }
});

await test("announcer says recording without the elapsed time and the timer is not a live region", async () => {
  let now = 0;
  Object.defineProperty(performance, "now", { configurable: true, value: () => now });
  try {
    await click(find(".record-button"));
    assert(announced() === "Recording", `Wrong announcement while recording: ${announced()}`);
    const node = announcer();
    now = 3000;
    const elapsed = [...timers.values()].filter((t) => t.delay === 250);
    assert(elapsed.length > 0, "Elapsed timer not installed");
    for (let i = 0; i < 3; i++) {
      elapsed.forEach((t) => t.callback());
      await settle();
    }
    assert(find(".recording")?.textContent.includes("00:03"), "Elapsed timer did not advance");
    assert(announcer() === node && announced() === "Recording", `Timer changed the announcement: ${announced()}`);
    assert(!find(".recording").hasAttribute("aria-live"), "Elapsed timer is still a live region");
  } finally {
    delete performance.now;
  }
});

await test("announcer repeats the visible saved message after stopping", async () => {
  await click(find(".record-button"));
  await click(find(".record-button"));
  const visible = squash(find(".saved").textContent);
  assert(visible.includes(savedFile), `Saved message missing: ${visible}`);
  assert(announced() === visible, `Announcer differs from the saved message: ${announced()} / ${visible}`);
  assert(!find(".saved-row").hasAttribute("aria-live"), "Saved row is still a live region");
});

await test("stopping clears the warning so the completed status does not change the announcement", async () => {
  mock.status = { ...idle, recording: true, warning: "Disk space is low" };
  await poll();
  assert(announced() === "Recording Disk space is low", `Warning while recording not announced: ${announced()}`);
  await click(find(".record-button"));
  const visible = squash(find(".saved").textContent);
  assert(visible.includes(savedFile), `Saved message missing: ${visible}`);
  assert(!find(".warning"), "A stale warning is still shown after stopping");
  assert(announced() === visible, `Announcer kept the stale warning: ${announced()}`);
  const node = announcer();
  await poll();
  assert(announcer() === node && announced() === visible, `Completed status changed the announcement: ${announced()}`);
  assert(!find(".warning"), "Completed status showed a warning");
});

await test("announcer appends a warning to the saved message and ignores repeated status", async () => {
  mock.status = { ...idle, warning: "Cannot record audio" };
  await poll();
  assert(announced() === "Cannot record audio", `Warning alone not announced: ${announced()}`);
  assert(!find(".warning").hasAttribute("role"), "Warning keeps its own status role");
  mock.status = { ...idle, saved_path: savedFile, warning: "Cannot record audio" };
  await poll();
  const saved = squash(find(".saved").textContent);
  assert(announced() === `${saved} Cannot record audio`, `Warning not appended: ${announced()}`);
  const node = announcer();
  await poll();
  await poll();
  assert(announcer() === node && announced() === `${saved} Cannot record audio`, `Repeated status changed the announcement: ${announced()}`);
});

await test("announcer survives opening and closing settings unchanged", async () => {
  mock.status = { ...idle, saved_path: savedFile, saved_by_hotkey: true };
  await poll();
  const node = announcer();
  const text = announced();
  assert(text.includes("Stopped by the hotkey") && text.includes(savedFile), `Unexpected announcement: ${text}`);
  await click(gear());
  assert(find(".settings-page"), "Settings did not open");
  assert(announcers().length === 2 && announcer() === node && announced() === text, "Announcer changed while settings were open");
  await click(gear());
  assert(find(".main-view"), "Main page did not return");
  assert(announcers().length === 2 && announcer() === node && announced() === text, "Announcer was recreated or changed on return");
});

await test("hotkey cancellation queues restoration after pending capture", async () => {
  await click(gear());
  const begin = deferred();
  mock.handlers.set("begin_hotkey_capture", () => begin.promise);
  const button = find(".hotkey-capture");
  const initialEnds = mock.calls.filter((c) => c === "end_hotkey_capture").length;
  await click(button);
  button.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
  await settle();
  assert(mock.calls.filter((c) => c === "end_hotkey_capture").length === initialEnds, "Restoration overtook pending capture");
  mock.hotkeyRegistered = false;
  begin.resolve(hotkeyStatus());
  await settle();
  assert(mock.calls.filter((c) => c === "end_hotkey_capture").length === initialEnds + 1, "Cancellation did not restore hotkey");
  assert(button.textContent.includes("Ctrl+Shift+F9"), "Stale begin result revived capture");
});

await test("Shift+Tab during hotkey capture cancels without registering", async () => {
  await click(gear());
  const button = find(".hotkey-capture");
  const initialEnds = mock.calls.filter((c) => c === "end_hotkey_capture").length;
  await click(button);
  await settle();
  const before = mock.calls.length;
  const event = new KeyboardEvent("keydown", { key: "Tab", code: "Tab", shiftKey: true, bubbles: true, cancelable: true });
  button.dispatchEvent(event);
  await settle();
  assert(!mock.calls.slice(before).includes("apply_hotkey"), "Shift+Tab was registered as a hotkey");
  assert(!event.defaultPrevented, "Shift+Tab default action was prevented");
  assert(mock.calls.filter((c) => c === "end_hotkey_capture").length === initialEnds + 1, "Shift+Tab did not end capture");
});

const pressSemicolon = (keyCode) => press(";", { code: "Semicolon", keyCode, ctrlKey: true, altKey: true });

for (const [name, key, init, stored] of [
  // A Japanese keyboard sends VK_OEM_PLUS for the key at the US semicolon.
  ["a Japanese semicolon", ";", { code: "Semicolon", keyCode: 187 }, "Ctrl+Equal"],
  ["a shifted Japanese semicolon", "+", { code: "Semicolon", keyCode: 187, shiftKey: true }, "Ctrl+Shift+Equal"],
  ["the A of an AZERTY keyboard", "a", { code: "KeyQ", keyCode: 65 }, "Ctrl+KeyA"],
  ["keypad 1 without NumLock", "End", { code: "Numpad1", keyCode: 35 }, "Ctrl+End"],
]) {
  await test(`Windows stores the virtual key of ${name}`, async () => {
    await click(gear());
    await click(find(".hotkey-capture"));
    await press(key, { ctrlKey: true, ...init });
    assert(mock.settings.hotkey === stored, `Stored ${mock.settings.hotkey}`);
  });
}

const hotkeyKeyA = { key: "a", code: "KeyA", keyCode: 65, ctrlKey: true };
for (const [platform, moment] of [["Win32", "down"], ["Linux x86_64", "release"]]) {
  await test(`a bare letter leaves hotkey capture open for F5 on ${platform}`, async () => {
    await click(gear());
    await click(find(".hotkey-capture"));
    await press("r", { code: "KeyR", keyCode: 82 });
    assert(!mock.calls.includes("apply_hotkey") && find("#hotkey-status").textContent.includes("Ctrl"),
      "A bare letter should leave capture active with a modifier hint");
    await press("F5", { code: "F5", keyCode: 116 });
    assert(mock.settings.hotkey === "F5", `Stored ${mock.settings.hotkey}`);
  }, { setup: () => { mock.platform = platform; } });

  await test(`navigation keys work alone on ${platform}`, async () => {
    await click(gear());
    for (const [code, keyCode] of [["PageUp", 33], ["PageDown", 34], ["Home", 36], ["End", 35]]) {
      await click(find(".hotkey-capture"));
      await press(code, { code, keyCode });
      assert(mock.settings.hotkey === code, `${code} saved as ${mock.settings.hotkey}`);
    }
  }, { setup: () => { mock.platform = platform; } });

  await test(`a new hotkey is registered on key ${moment} on ${platform}`, async () => {
    await click(gear());
    const button = find(".hotkey-capture");
    await click(button);
    keyEvent(button, "keydown", "a", hotkeyKeyA);
    // A key that is still down repeats on X11 and would start a recording through the new hotkey.
    keyEvent(button, "keydown", "a", { ...hotkeyKeyA, repeat: true });
    await settle();
    assert(mock.calls.includes("apply_hotkey") === (moment === "down"),
      `The hotkey was ${moment === "down" ? "not registered" : "registered"} while its key was down`);
    keyEvent(button, "keyup", "a", hotkeyKeyA);
    await settle();
    assert(mock.calls.filter((call) => call === "apply_hotkey").length === 1 && mock.settings.hotkey === "Ctrl+KeyA",
      `Stored ${mock.settings.hotkey}`);
  }, { setup: () => { mock.platform = platform; } });
}

await test("a second combination pressed before the first key is released is ignored on Linux", async () => {
  await click(gear());
  const button = find(".hotkey-capture");
  await click(button);
  keyEvent(button, "keydown", "a", hotkeyKeyA);
  keyEvent(button, "keydown", "b", { key: "b", code: "KeyB", keyCode: 66, ctrlKey: true });
  keyEvent(button, "keyup", "b", { key: "b", code: "KeyB", keyCode: 66, ctrlKey: true });
  await settle();
  assert(!mock.calls.includes("apply_hotkey"), "A hotkey was registered while the first key was down");
  keyEvent(button, "keyup", "a", hotkeyKeyA);
  await settle();
  assert(mock.calls.filter((call) => call === "apply_hotkey").length === 1 && mock.settings.hotkey === "Ctrl+KeyA",
    `Stored ${mock.settings.hotkey}`);
}, { setup: () => { mock.platform = "Linux x86_64"; } });

await test("a hotkey capture cancelled while the key is down registers nothing on Linux", async () => {
  await click(gear());
  const button = find(".hotkey-capture");
  await click(button);
  keyEvent(button, "keydown", "a", hotkeyKeyA);
  keyEvent(button, "keydown", "Escape", { code: "Escape" });
  keyEvent(button, "keyup", "a", hotkeyKeyA);
  await settle();
  assert(!mock.calls.includes("apply_hotkey") && mock.calls.includes("end_hotkey_capture"),
    "A cancelled capture registered its hotkey");
}, { setup: () => { mock.platform = "Linux x86_64"; } });

await test("a virtual key without a hotkey name is refused and capturing goes on", async () => {
  await click(gear());
  await click(find(".hotkey-capture"));
  await press("Clear", { code: "Numpad5", keyCode: 12, ctrlKey: true });
  assert(!mock.calls.includes("apply_hotkey"), "Keypad 5 without NumLock was stored");
  assert(find("#hotkey-status").textContent.trim() === "This key cannot be used as a hotkey", "The refusal is not explained");
  await pressSemicolon(187);
  assert(mock.settings.hotkey === "Ctrl+Alt+Equal", "Capturing did not go on");
});

await test("a key that an IME handles is ignored and capturing goes on", async () => {
  await click(gear());
  await click(find(".hotkey-capture"));
  const hint = find("#hotkey-status").textContent;
  await pressSemicolon(229);
  assert(!mock.calls.includes("apply_hotkey") && find("#hotkey-status").textContent === hint, "The IME key was used");
  await pressSemicolon(187);
  assert(mock.settings.hotkey === "Ctrl+Alt+Equal", "Capturing did not go on");
});

await test("canceling capture drops a key whose name is still being requested", async () => {
  await click(gear());
  const button = find(".hotkey-capture");
  await click(button);
  const name = deferred();
  mock.handlers.set("hotkey_key_name", () => name.promise);
  await pressSemicolon(187);
  await press("Escape", { code: "Escape", keyCode: 27 });
  await click(button);
  name.resolve("Equal");
  await settle();
  assert(!mock.calls.includes("apply_hotkey") && button.classList.contains("capturing"), "A late name was applied");
});

await test("Linux stores the letter that the layout types", async () => {
  await click(gear());
  await click(find(".hotkey-capture"));
  await press("A", { code: "KeyQ", ctrlKey: true, shiftKey: true });
  assert(mock.settings.hotkey === "Ctrl+Shift+KeyA", `Stored ${mock.settings.hotkey}`);
}, { setup: () => { mock.platform = "Linux x86_64"; } });

await test("Linux stores the position of a key that types no letter", async () => {
  await click(gear());
  await click(find(".hotkey-capture"));
  await pressSemicolon(187);
  assert(mock.settings.hotkey === "Ctrl+Alt+Semicolon" && !mock.calls.includes("hotkey_key_name"),
    `Stored ${mock.settings.hotkey}`);
}, { setup: () => { mock.platform = "Linux x86_64"; } });

await test("unmount restores hotkey after pending capture", async () => {
  await click(gear());
  const begin = deferred();
  mock.handlers.set("begin_hotkey_capture", () => begin.promise);
  await click(find(".hotkey-capture"));
  const before = mock.calls.length;
  await unmount(component);
  component = undefined;
  mock.hotkeyRegistered = false;
  begin.resolve(hotkeyStatus());
  await settle();
  assert(mock.calls.slice(before).includes("end_hotkey_capture"), "Disposal did not restore hotkey");
});

await test("the input log is opt-in and listed in the summary", async () => {
  const summary = () => find(".summary").textContent.includes("Input log");
  assert(!summary(), "Input log shown by default");
  await click(gear());
  const checkbox = find('.input-log input[type="checkbox"]');
  assert(checkbox && !checkbox.checked, "Input log enabled by default");
  assert(checkbox.labels[0].textContent.trim() === "Log keyboard and mouse input", "Wrong input log label");
  await click(checkbox);
  assert(mock.settings.with_input_log === true, "Input log choice was not saved");
  await click(gear());
  assert(summary(), "Enabled log missing from summary");
  await click(gear());
  await click(find(".input-log input"));
  assert(mock.settings.with_input_log === false, "Disabling input log was not saved");
  await click(gear());
  assert(!summary(), "Disabled log left in summary");
}, { setup: () => { mock.settings.with_input_log = false; } });

for (const [language, description, label, warning] of [
  ["en", "Saves keystrokes, mouse clicks, wheel steps and cursor positions during recording to a separate file next to the video.",
    "Caution:", "The keys you press to enter passwords and other sensitive information are saved too, exactly as pressed. " +
    "Do not type sensitive information while recording."],
  ["ja", "録画中のキー操作とマウス操作（カーソルの位置、クリック、ホイール）を、動画と同じフォルダーに別のファイルとして保存します。",
    "【注意】", "パスワードなどの機密情報を入力したときのキー操作も、そのまま保存されます。録画中は機密情報を入力しないでください。"],
]) {
  await test(`the input log describes what is saved apart from its caution in ${language}`, async () => {
    await click(gear(language));
    const [hint, caution] = find('.input-log input[type="checkbox"]').getAttribute("aria-describedby").split(" ")
      .map((id) => document.getElementById(id));
    assert(hint.textContent.trim() === description, "Wrong input log description");
    const marker = caution.querySelector("strong").textContent;
    assert(marker.trim() === label && caution.textContent.trim() === marker + warning, "Wrong or unlabeled input log caution");
    await atAppSize(320, 200, async () => {
      const bounds = find(".input-log").getBoundingClientRect();
      for (const note of [hint, caution]) {
        visibleBox(note, bounds, "Input log note");
        assert(note.scrollWidth <= note.clientWidth, "Input log note overflows sideways");
      }
    });
  }, { setup: () => { mock.settings.language = language; } });
}

const trayCheckbox = () => [...document.querySelectorAll('.checkbox input[type="checkbox"]')]
  .find((input) => input.labels[0].textContent.trim() === "Minimize to the system tray");

await test("storing the minimized window in the tray is off by default and saved on change", async () => {
  await click(gear());
  const checkbox = trayCheckbox();
  assert(checkbox && !checkbox.checked, "Tray option missing or on by default");
  const labels = [...document.querySelectorAll(".checkbox")].map((label) => label.textContent.trim());
  assert(labels.indexOf("Minimize to the system tray") === labels.indexOf("Minimize when recording starts") + 1,
    "Tray option does not follow the minimize option");
  await click(checkbox);
  assert(mock.settings.minimize_to_tray === true, "Enabling the tray option was not saved");
  await click(trayCheckbox());
  assert(mock.settings.minimize_to_tray === false, "Disabling the tray option was not saved");
});

await test("Linux shows no tray option", async () => {
  await click(gear());
  assert(find(".checkbox") && !trayCheckbox(), "Tray option shown on Linux");
}, { setup: () => { mock.platform = "Linux x86_64"; } });

await test("a refused input log change cannot leak into the next save if reload fails", async () => {
  await click(gear());
  mock.handlers.set("update_settings", () => Promise.reject("Save failed"));
  mock.handlers.set("get_settings", () => Promise.reject("Reload failed"));
  const checkbox = find(".input-log input");
  await click(checkbox);
  assert(!checkbox.checked && find('[role="alert"]').textContent.includes("Reload failed"), "Rollback failed");
  mock.handlers.delete("update_settings");
  await changeSelect("#fps", "30");
  assert(mock.settings.fps === 30 && !mock.settings.with_input_log, "A refused change was persisted");
}, { setup: () => { mock.settings.with_input_log = false; } });

await test("ordinary settings save preserves control focus", async () => {
  await click(gear());
  const save = deferred();
  mock.handlers.set("update_settings", () => save.promise);
  const checkbox = find('.checkbox input[type="checkbox"]');
  await click(checkbox);
  assert(find("fieldset.settings").disabled, "Save did not disable settings");
  save.resolve(hotkeyStatus());
  await settle();
  assert(document.activeElement === checkbox, "Ordinary save lost keyboard focus");
});

const settingsAlerts = () => [...document.querySelectorAll('.settings-errors > [role="alert"]')].map((alert) => alert.textContent);
const hotkeyFailure = "Could not register the hotkey: in use";
const failedHotkey = {
  setup: () => mock.handlers.set("end_hotkey_capture", () =>
    Promise.reject({ message: hotkeyFailure, status: hotkeyStatus() })),
};
const settingsCheckbox = (label) => [...document.querySelectorAll(".checkbox")]
  .find((item) => item.textContent.trim().startsWith(label)).querySelector("input");

await test("a pending settings save leaves a CLI recording stoppable with the hotkey disabled", async () => {
  await click(gear());
  const save = deferred();
  mock.handlers.set("update_settings", () => save.promise);
  await click(settingsCheckbox("Include cursor"));
  mock.status = { ...startMockRecording(), from_cli: true };
  await poll();
  assert(find(".locked-hint"), "Settings save hid the active recording");
  await click(gear());
  assert(!find(".record-button").disabled && !find(".hotkey-hint"), "Stop required a hotkey or the pending settings save");
  await click(find(".record-button"));
  save.resolve(hotkeyStatus());
  await settle();
  assert(find(".saved")?.textContent.includes(savedFile) && !find(".record-button").disabled, "The settings save hid the result");
}, { setup: () => { mock.settings.hotkey_enabled = false; } });

await test("a launch hotkey error survives unrelated saves and clears once a hotkey applies", async () => {
  await click(gear());
  assert(same(settingsAlerts(), [hotkeyFailure]), "Launch error missing");
  await click(settingsCheckbox("Include cursor"));
  assert(same(settingsAlerts(), [hotkeyFailure]), "An unrelated save hid the hotkey error");
  mock.handlers.set("update_settings", () => Promise.reject("Save failed"));
  await click(settingsCheckbox("Include cursor"));
  assert(same(settingsAlerts(), [hotkeyFailure, "Save failed"]), `Wrong errors: ${settingsAlerts()}`);
  await click(settingsCheckbox("Enable hotkey"));
  assert(settingsAlerts().includes(hotkeyFailure), "A failed switch-off hid the hotkey error");
  await click([...document.querySelectorAll("button")].find((button) => button.textContent.trim() === "Reset to default"));
  assert(mock.calls.includes("apply_hotkey") && !settingsAlerts().length, "Errors survived a successful apply");
}, failedHotkey);

await test("switching the hotkey off clears its launch error", async () => {
  await click(gear());
  await click(settingsCheckbox("Enable hotkey"));
  assert(mock.settings.hotkey_enabled === false && !settingsAlerts().length, "Error survived switching the hotkey off");
}, failedHotkey);

const saveDirApplied = () => argsOf("update_settings").map((args) => args.settings.save_dir);

await test("an unavailable system locale falls back to English", () => {
  assert(document.documentElement.lang === "en" && gear(), "Missing English fallback");
  assert(getComputedStyle(find(".app")).visibility === "visible", "Page stayed hidden");
}, { setup: () => mock.handlers.set("system_locale", () => Promise.reject("Unavailable")) });

await test("a settings load failure and a status failure remain visible in the system language", async () => {
  assert(document.documentElement.lang === "ja" && find('[aria-label="設定"]'), "System language ignored");
  assert(getComputedStyle(find(".app")).visibility === "visible", "Page stayed hidden");
  assert(same(alerts(), ["read failed", "録画状態を取得できませんでした: connection lost"]), "An initialization failure is hidden");
  mock.handlers.delete("recording_status");
  await poll();
  assert(same(alerts(), ["read failed"]), "A successful poll did not clear only the status error");
}, { setup: () => {
  mock.handlers.set("system_locale", () => "ja");
  mock.handlers.set("get_settings", () => Promise.reject("read failed"));
  mock.handlers.set("recording_status", () => Promise.reject("connection lost"));
} });

for (const statusFirst of [true, false]) {
  const status = deferred();
  const settings = deferred();
  await test(`first-run failures remain visible when ${statusFirst ? "status" : "settings"} settles first`, async () => {
    const recordingError = "Recording target unavailable";
    const settingsError = "Settings request lost";
    if (statusFirst) {
      status.resolve(failMockStart(recordingError));
      await settle();
      settings.reject(settingsError);
    } else {
      settings.reject(settingsError);
      await settle();
      status.resolve(failMockStart(recordingError));
    }
    await settle();
    assert(same(alerts(), [recordingError, settingsError]), "One startup failure hid the other");
  }, {
    setup: () => {
      mock.handlers.set("get_settings", () => settings.promise);
      mock.handlers.set("recording_status", () => status.promise);
    },
    ready: () => mock.calls.includes("get_settings") && mock.calls.includes("recording_status"),
  });
}

await test("only a status snapshot clears a polling error during recording controls", async () => {
  const statusError = "Could not get recording status: Connection lost";
  mock.handlers.set("recording_status", () => Promise.reject("Connection lost"));
  await poll();
  await click(gear());
  assert(find(".settings-page") && same(alerts(), [statusError]), "Status error missing in settings");
  await click(gear());
  await click(find('button[aria-label="Refresh monitor list"]'));
  assert(same(alerts(), [statusError]), "Refresh cleared the polling error");
  mock.handlers.set("start_recording", () => Promise.reject("Start request lost"));
  await click(find(".record-button"));
  assert(same(alerts(), ["Start request lost", statusError]), "A rejected operation cleared the polling error");
  mock.handlers.delete("start_recording");
  await click(find(".record-button"));
  assert(find(".record-button").textContent.includes("Stop recording") && !alerts().length,
    "The accepted Start snapshot did not clear the polling error");
});

async function changeSelect(selector, value) {
  const control = find(selector);
  assert(control && !control.matches(":disabled"), `${selector} unavailable`);
  control.focus();
  control.value = value;
  assert(control.value === value, `${selector} has no ${value} option`);
  control.dispatchEvent(new Event("change", { bubbles: true }));
  await settle();
}

const changeLanguage = (value) => changeSelect("#language", value);

await test("language follows Windows until overridden and persists across remounts", async () => {
  const japaneseGear = () => find('button[aria-label="設定"]');
  assert(document.documentElement.lang === "ja" && japaneseGear()?.title === "設定", "System language ignored");
  assert(find(".record-button").textContent.trim() === "録画開始", "Wrong recording label");
  assert(find(".summary").textContent.includes("音声あり"), "Settings summary not localized");
  await click(japaneseGear());
  assert(find('label[for="language"]')?.textContent.trim() === "言語", "Language label missing");
  assert(find("#language").value === "system", "System choice missing");
  const input = find("#save-dir");
  input.value = "D:\\Clips";
  input.dispatchEvent(new Event("input", { bubbles: true }));
  await changeLanguage("en");
  assert(document.documentElement.lang === "en" && gear() && find("#settings-heading").textContent === "Settings", "English did not apply in place");
  assert(document.activeElement === find("#language"), "Language switch lost focus");
  assert(input.value === "D:\\Clips" && saveDirApplied()[0] === "C:\\Videos", "Language switch lost or applied a draft");
  await click(find('.checkbox input[type="checkbox"]'));
  await click(find(".hotkey-capture"));
  await press("r", { code: "KeyR", keyCode: 82, ctrlKey: true, altKey: true });
  assert(mock.settings.language === "en" && !mock.settings.with_cursor && mock.settings.hotkey === "Ctrl+Alt+KeyR", "Setting or shortcut save lost the preference");
  await unmount(component);
  component = mount(Page, { target: find("#app") });
  await settle();
  assert(gear() && document.documentElement.lang === "en", "Override lost after reopening");
  await click(gear());
  await changeLanguage("system");
  assert(japaneseGear() && mock.settings.language === "system", "Returning to the Windows language failed");
}, { setup: () => mock.handlers.set("system_locale", () => "ja") });

await test("a failed language save restores the previous choice, focus and folder draft", async () => {
  await click(gear());
  await changeLanguage("ja");
  assert(mock.settings.language === "ja" && find('[aria-label="最小化"]'), "Japanese override missing");
  const input = find("#save-dir");
  input.value = "D:\\Pending";
  input.dispatchEvent(new Event("input", { bubbles: true }));
  const save = deferred();
  mock.handlers.set("update_settings", () => save.promise);
  await changeLanguage("en");
  assert(find("fieldset.settings").disabled, "Controls enabled during language save");
  save.reject("Could not save the settings: access denied");
  await settle();
  assert(document.documentElement.lang === "ja" && find("#language").value === "ja", "Failed language was kept");
  assert(input.value === "D:\\Pending" && document.activeElement === find("#language"), "Draft or focus lost");
  assert(find('[role="alert"]')?.textContent.includes("設定を保存できませんでした: access denied"), "Missing translated error or detail");

  mock.handlers.set("get_settings", () => Promise.reject("read failed"));
  await changeLanguage("en");
  assert(document.documentElement.lang === "ja" && find("#language").value === "ja", "Failed reload undid rollback");
  assert(find('[role="alert"]')?.textContent.includes("設定を保存できませんでした: access denied（設定の再読み込み時: read failed）"), "Missing recovery details");
});

for (const via of ["form submission", "apply button click"]) {
  await test(`save folder applies once through ${via} and keeps focus`, async () => {
    await click(gear());
    const input = find("#save-dir");
    assert(input?.form, "Save folder input is not inside a form");
    const button = input.form.querySelector("button");
    assert(button?.textContent.trim() === "Apply" && button.type === "submit", "Apply is not the form's submit button");
    const before = saveDirApplied().length;
    const save = deferred();
    mock.handlers.set("update_settings", (args) => { mock.settings = { ...args.settings }; return save.promise; });
    input.focus();
    input.value = "D:\\Clips";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    await settle();
    assert(saveDirApplied().length === before, "Typing applied the draft");
    if (via === "form submission") {
      input.form.requestSubmit();
      await settle();
    } else {
      await click(button);
    }
    assert(find("fieldset.settings").disabled, "Save did not disable settings");
    await frame();
    save.resolve(hotkeyStatus());
    await settle();
    const applied = saveDirApplied().slice(before);
    assert(applied.length === 1 && applied[0] === "D:\\Clips", `Wrong saves: ${JSON.stringify(applied)}`);
    assert(document.activeElement === (via === "form submission" ? input : button), "Save lost keyboard focus");
  });
}

for (const destination of ["main", "caption"]) {
  await test(`settings save preserves navigation to ${destination}`, async () => {
    await click(gear());
    const save = deferred();
    mock.handlers.set("update_settings", () => save.promise);
    await click(find('.checkbox input[type="checkbox"]'));
    const target = destination === "main" ? gear() : find('button[aria-label="Minimize"]');
    await click(target);
    save.resolve(hotkeyStatus());
    await settle();
    assert(find(destination === "main" ? ".main-view" : ".settings-page"), "Save changed page after navigation");
    assert(document.activeElement === target, "Save stole deliberately moved focus");
  });
}

await test("failed settings save restores saved value and focus", async () => {
  await click(gear());
  const save = deferred();
  mock.handlers.set("update_settings", () => save.promise);
  const checkbox = find('.checkbox input[type="checkbox"]');
  await click(checkbox);
  assert(!checkbox.checked, "Setting did not change optimistically");
  save.reject("Save failed");
  await settle();
  assert(checkbox.checked && !find("fieldset.settings").disabled, "Failed save did not restore saved setting");
  assert(find('[role="alert"]')?.textContent === "Save failed", "Settings failure missing");
  assert(document.activeElement === checkbox, "Failed save lost control focus");
});

await test("a failed input log save is shown after leaving settings", async () => {
  await click(gear());
  const save = deferred();
  const error = "Could not save the settings: access denied";
  mock.handlers.set("update_settings", () => save.promise);
  const checkbox = find(".input-log input");
  await click(checkbox);
  assert(!checkbox.checked && find("fieldset.settings").disabled, "The change did not start a save");

  await click(gear());
  assert(find(".main-view") && !alerts().length, "The recorder showed an error before the save failed");
  save.reject(error);
  await settle();
  assert(find(".main-view") && same(alerts(), [error]), "Save failure missing from the recorder");

  await click(gear());
  assert(same(settingsAlerts(), [error]) && find(".input-log input").checked, "Settings lost the error or the saved value");
  await click(gear());
  assert(!alerts().length, "The recorder still showed the error after opening Settings");
}, { setup: () => { mock.settings.with_input_log = true; } });

const modeRadio = (mode) => find(`input[name="capture-mode"][value="${mode}"]`);
const regionButton = () => find(".region-button");
const regionSummary = () => find("#region-summary")?.textContent.trim();
const hotkeyTarget = () => argsOf("set_hotkey_target").at(-1)?.target;
const firstRegion = { monitor_index: 1, x: 100, y: 200, width: 1280, height: 720 };
const twoMonitors = () => mock.handlers.set("list_monitors", () => [
  { index: 1, name: "Monitor 1", width: 1920, height: 1080 },
  { index: 2, name: "Monitor 2", width: 2560, height: 1440 },
]);

await test("region mode records only the selected region", async () => {
  await click(modeRadio("region"));
  assert(regionButton()?.textContent.trim() === "Select region", "Region button missing");
  assert(regionSummary() === "No region selected", "Summary shown without a region");
  assert(find(".record-button").disabled, "Recording enabled without a region");
  assert(hotkeyTarget() === null, "Hotkey kept a target without a region");
  const first = deferred();
  mock.handlers.set("select_region", () => first.promise);
  await click(regionButton());
  assert(argsOf("select_region")[0].monitorIndex === 1 &&
    argsOf("select_region")[0].initialRegion === null &&
    same(argsOf("select_region")[0].expectedMonitor, { name: "Monitor", devicePath: "" }),
    "Selection did not open empty on the chosen display with an empty device path");
  first.resolve(firstRegion);
  await settle();
  const target = { kind: "region", ...firstRegion };
  assert(regionSummary() === "1280 × 720 · Position 100, 200", `Wrong summary: ${regionSummary()}`);
  assert(regionButton().textContent.trim() === "Adjust region", "Button did not offer adjustment");
  assert(!find(".record-button").disabled, "Recording disabled with a region");
  assert(same(hotkeyTarget(), target), "Hotkey target is not the region");
  assert(document.activeElement === regionButton(), "Focus did not return after selection");

  const again = deferred();
  mock.handlers.set("select_region", () => again.promise);
  await click(regionButton());
  assert(same(argsOf("select_region").at(-1).initialRegion, firstRegion), "Adjustment did not send the confirmed region");
  assert(find(".record-button").disabled, "Recording enabled while selecting");
  again.resolve(null);
  await settle();
  assert(regionSummary() === "1280 × 720 · Position 100, 200", "Cancelled selection dropped the region");
  assert(!find(".record-button").disabled, "Recording disabled after cancelled selection");
  assert(document.activeElement === regionButton(), "Focus did not return after cancel");
  await click(find(".record-button"));
  assert(same(argsOf("start_recording")[0]?.target, target), "Recording did not use the region");
});

await test("a CLI recording can be stopped but not started while a region is being selected", async () => {
  await click(modeRadio("region"));
  mock.handlers.set("select_region", () => firstRegion);
  await click(regionButton());
  const button = find(".record-button");
  assert(!button.disabled, "Recording disabled with a region");
  mock.handlers.set("select_region", () => new Promise(() => {}));
  await click(regionButton());
  startMockRecording();
  await poll();
  assert(!button.disabled, "Stop is unavailable during region selection");
  await click(button);
  assert(!mock.status.recording && argsOf("stop_recording").length === 1, "The recording did not stop");
  assert(button.disabled && !argsOf("start_recording").length, "Start is available during region selection");
});

await test("region selection failure shows the error and returns focus", async () => {
  await click(modeRadio("region"));
  mock.handlers.set("select_region", () => Promise.reject("Could not select the region"));
  await click(regionButton());
  assert(find('[role="alert"]')?.textContent === "Could not select the region", "Selection failure missing");
  assert(regionButton().textContent.trim() === "Select region", "Failure produced a region");
  assert(document.activeElement === regionButton(), "Focus did not return after failure");
});

await test("a region selection failure preserves deliberately moved caption focus", async () => {
  await click(modeRadio("region"));
  const selection = deferred();
  mock.handlers.set("select_region", () => selection.promise);
  await click(regionButton());
  const caption = find('button[aria-label="Minimize"]');
  caption.focus();
  selection.reject("Could not select the region");
  await settle();
  assert(same(alerts(), ["Could not select the region"]), "Selection failure missing");
  assert(document.activeElement === caption && !regionButton().disabled, "Selection failure stole focus or blocked retry");
});

await test("a completion without a recovery path survives a later region error", async () => {
  const error = "Recording failed: Device removed";
  const settings = {
    codec: "h264", fps: 60, video_bitrate_kbps: 15000, audio_bitrate_kbps: null,
    with_audio: false, with_cursor: true, with_input_log: false,
  };
  await click(find(".record-button"));
  completeMockRecording({ error, settings });
  await poll();
  await click(modeRadio("region"));
  mock.handlers.set("select_region", () => Promise.reject("Selection failed"));
  await click(regionButton());
  assert(same(alerts(), [error, "Selection failed"]) && !revealButton(), "The region error hid the completion");
  mock.handlers.set("recording_status", () => Promise.reject("Connection lost"));
  await poll();
  assert(same(alerts(), [error, "Selection failed", "Could not get recording status: Connection lost"]),
    "A polling failure hid the completion or the region error");
  mock.handlers.delete("recording_status");
  await poll();
  assert(same(alerts(), [error, "Selection failed"]), "A recovered snapshot cleared the wrong alert");
});

await test("a retained recording failure cannot replace a later selection error or close settings", async () => {
  const startError = "Start failed";
  mock.handlers.set("start_recording", () => failMockStart(startError));
  await click(find(".record-button"));
  await click(modeRadio("region"));
  mock.handlers.set("select_region", () => Promise.reject("Selection failed"));
  await click(regionButton());
  await poll();
  assert(find('[role="alert"]')?.textContent === "Selection failed", "Old recording error replaced selection error");
  await click(gear());
  await poll();
  assert(find(".settings-page"), "Old recording error closed settings");

  failMockStart(startError);
  await poll();
  assert(find('[role="alert"]')?.textContent === startError, "A new failure with the same text was ignored");
  failMockStart("New failure");
  await poll();
  assert(find('[role="alert"]')?.textContent === "New failure", "New recording error was lost");
  startMockRecording();
  await poll();
  assert(!find('[role="alert"]'), "Recording did not clear the failure");
  completeMockRecording({ error: "New failure" });
  await poll();
  assert(find('[role="alert"]')?.textContent === "New failure", "Recurring failure was lost");
});

await test("switching display hides the selected region", async () => {
  await click(modeRadio("region"));
  mock.handlers.set("select_region", () => firstRegion);
  await click(regionButton());
  assert(regionButton().textContent.trim() === "Adjust region", "Region not selected");
  const select = find("#monitor");
  select.selectedIndex = 1;
  select.dispatchEvent(new Event("change", { bubbles: true }));
  await settle();
  assert(regionSummary() === "No region selected", "Region of another display still shown");
  assert(regionButton().textContent.trim() === "Select region", "Button kept reselection label");
  assert(find(".record-button").disabled, "Recording enabled with another display's region");
  assert(hotkeyTarget() === null, "Hotkey kept another display's region");
}, { setup: twoMonitors });

function holdHotkeyTargetWrites() {
  const writes = [];
  let applied = hotkeyTarget();
  mock.handlers.set("set_hotkey_target", (args) => {
    const write = deferred();
    writes.push({ ...args, ...write });
    return write.promise.then(() => {
      const reply = applyHotkeyTarget(args);
      if (reply.applied) applied = args.target;
      return reply;
    });
  });
  return { writes, applied: () => applied };
}

for (const [latestMode, latestTarget] of [
  ["monitor", { kind: "monitor", monitor_index: 1 }],
  ["region", null],
]) {
  await test(`out-of-order hotkey writes restore the latest ${latestMode} selection`, async () => {
    const { writes, applied } = holdHotkeyTargetWrites();
    const windowTarget = { kind: "window", hwnd: 42 };
    const expectedMonitor = latestMode === "monitor" ? { name: "Monitor", devicePath: "" } : null;
    await click(modeRadio("window"));
    await click(modeRadio(latestMode));
    assert(writes.length === 2 && same(writes[0].target, windowTarget) && same(writes[1].target, latestTarget),
      "The new selection waited for the old write");
    assert(writes[0].expectedMonitor === undefined && same(writes[1].expectedMonitor, expectedMonitor),
      "An expectation was sent with the wrong target");

    writes[1].resolve();
    await settle();
    assert(same(applied(), latestTarget) && writes.length === 2, "The newest target was not applied or retried too soon");
    writes[0].resolve();
    await settle();
    assert(same(applied(), latestTarget) && writes.length === 2 && !alerts().length,
      "A late write replaced the latest selection or forced an unnecessary resend");
  });
}

await test("the latest selection retries a revision conflict and reports only its failure", async () => {
  const { writes } = holdHotkeyTargetWrites();
  await click(modeRadio("window"));
  await click(modeRadio("region"));
  writes[0].resolve();
  await settle();
  writes[1].resolve();
  await settle();
  assert(writes.length === 3 && writes[2].target === null && !alerts().length, "The latest clear did not retry");
  assert(writes[2].revision === writes[0].revision + 1, "Retry did not use the current revision");
  assert(!find(".hotkey-hint"), "A pending clear showed a start hint without a target");
  writes[2].reject("The current target could not be set");
  await settle();
  assert(writes.length === 3 && alerts().length === 1 && alerts()[0].includes("The current target could not be set"), "The retry failure was lost");
  assert(find(".hotkey-hint").textContent.includes("Hotkey target not updated"), "A failed retry left the start hint");
});

await test("a single hotkey target change does not resend", async () => {
  const { writes, applied } = holdHotkeyTargetWrites();
  await click(modeRadio("window"));
  assert(writes.length === 1, "A single selection did not send a target");
  writes[0].resolve();
  await settle();
  assert(writes.length === 1 && same(applied(), { kind: "window", hwnd: 42 }), "A single write was resent or changed the target");
});

await test("empty window mode keeps the shortcut cleared after region mode", async () => {
  const monitor = { kind: "monitor", monitor_index: 1 };
  assert(same(hotkeyTarget(), monitor), "Monitor mode did not send its target");
  await click(modeRadio("region"));
  assert(hotkeyTarget() === null, "Region mode kept a hotkey target");
  await click(modeRadio("window"));
  assert(hotkeyTarget() === null, "Window mode restored the previous monitor");
}, { setup: () => mock.handlers.set("list_windows", () => []) });

await test("leaving a selected region for an empty window list clears the hotkey", async () => {
  await click(modeRadio("region"));
  mock.handlers.set("select_region", () => firstRegion);
  await click(regionButton());
  assert(same(hotkeyTarget(), { kind: "region", ...firstRegion }), "Region was not published");
  await click(modeRadio("window"));
  assert(find(".record-button").disabled, "Empty window list enabled recording");
  assert(hotkeyTarget() === null, "A hidden target is still active");
}, { setup: () => mock.handlers.set("list_windows", () => []) });

await test("empty window mode after clearing a region keeps the shortcut cleared", async () => {
  const monitor = { kind: "monitor", monitor_index: 1 };
  assert(same(hotkeyTarget(), monitor), "Initial monitor target missing");
  await click(modeRadio("region"));
  mock.handlers.set("select_region", () => firstRegion);
  await click(regionButton());
  assert(same(hotkeyTarget(), { kind: "region", ...firstRegion }), "Selected region was not published");
  const select = find("#monitor");
  select.selectedIndex = 1;
  select.dispatchEvent(new Event("change", { bubbles: true }));
  await settle();
  assert(regionSummary() === "No region selected" && hotkeyTarget() === null, "Display switch did not clear the region target");
  const afterClear = argsOf("set_hotkey_target").length;
  await click(modeRadio("window"));
  assert(find(".record-button").disabled, "Window mode unexpectedly has a selected window");
  assert(hotkeyTarget() === null, "Empty window mode restored the preceding monitor");
  assert(argsOf("set_hotkey_target").slice(afterClear).every(({ target }) => target === null), "A hidden region was restored as the hotkey target");
}, { setup: () => {
  twoMonitors();
  mock.handlers.set("list_windows", () => []);
} });

await test("monitor mode without a monitor sends no hotkey target", async () => {
  assert(hotkeyTarget() === null, "Monitor mode left the primary monitor shortcut active");
  await click(modeRadio("region"));
  assert(regionButton().disabled, "Region selection enabled without a display");
  assert(hotkeyTarget() === null, "Region mode kept a hotkey target");
}, {
  setup: () => mock.handlers.set("list_monitors", () => []),
  ready: () => find(".record-button")?.textContent.includes("Start recording"),
});

await test("refreshing after a window closes requires a new selection", async () => {
  await click(modeRadio("window"));
  assert(hotkeyTarget()?.hwnd === 42, "Initial window missing");
  const refresh = find(".refresh");
  mock.handlers.set("list_windows", () => []);
  await click(refresh);
  assert(hotkeyTarget() === null, "Empty list kept the previous shortcut");
  mock.handlers.set("list_windows", () => [{ hwnd: 43, title: "Other" }]);
  await click(refresh);
  await click(refresh);
  const picker = find("#window");
  assert(picker.selectedOptions[0]?.textContent.trim() === "Select a window to record", "Missing selection prompt");
  assert(hotkeyTarget() === null && find(".record-button").disabled, "Another window was selected silently");
  picker.selectedIndex = 1;
  picker.dispatchEvent(new Event("change", { bubbles: true }));
  await settle();
  assert(hotkeyTarget()?.hwnd === 43 && !find(".record-button").disabled, "Cannot select the replacement");
  await click(find(".record-button"));
  assert(argsOf("start_recording")[0].target.hwnd === 43, "Button and shortcut disagree");
});

const refreshMonitors = () => find('button[aria-label="Refresh monitor list"]');
const monitorPicker = () => find("#monitor");
const chooseMonitor = async (index) => {
  monitorPicker().selectedIndex = index;
  monitorPicker().dispatchEvent(new Event("change", { bubbles: true }));
  await settle();
};
const monitorSizes = (...sizes) => () => sizes.map(([index, width, height]) => ({ index, name: `Monitor ${index}`, width, height }));

await test("a Windows monitor with the same number and name needs reselection when its device path changes", async () => {
  const original = { name: "Monitor", devicePath: "test-display-a" };
  const replacement = { name: "Monitor", devicePath: "test-display-b" };
  const expectedHotkey = () => argsOf("set_hotkey_target").at(-1).expectedMonitor;
  assert(same(expectedHotkey(), original), "The default monitor was published without its identity");
  await click(modeRadio("region"));
  mock.handlers.set("select_region", () => firstRegion);
  await click(regionButton());
  assert(same(argsOf("select_region").at(-1).expectedMonitor, original), "The region selector used the wrong monitor identity");
  assert(same(expectedHotkey(), original), "The region hotkey used the wrong monitor identity");
  await click(find(".record-button"));
  assert(same(argsOf("start_recording").at(-1).expectedMonitor, original), "The region start lost its monitor identity");
  await click(find(".record-button"));

  mock.handlers.set("list_monitors", () => [{ index: 1, width: 1920, height: 1080, ...replacement }]);
  await click(refreshMonitors());
  assert(hotkeyTarget() === null && expectedHotkey() === null && regionButton().disabled,
    "The replacement monitor kept the old selection");
  await chooseMonitor(1);
  assert(regionSummary() === "No region selected", "The old region survived monitor replacement");
  await click(modeRadio("monitor"));
  assert(same(expectedHotkey(), replacement), "Reselection published the previous monitor identity");
  await click(find(".record-button"));
  assert(same(argsOf("start_recording").at(-1).expectedMonitor, replacement), "Start ignored the replacement monitor identity");
  assert(!document.body.textContent.includes("test-display-"), "The device path appeared in the UI");
}, {
  setup: () => mock.handlers.set("list_monitors", () => [
    { index: 1, name: "Monitor", width: 1920, height: 1080, devicePath: "test-display-a" },
  ]),
});

await test("a previously unknown Windows monitor path needs confirmation when it becomes available", async () => {
  mock.handlers.set("list_monitors", () => [
    { index: 1, name: "Monitor", width: 1920, height: 1080, devicePath: "test-display-b" },
  ]);
  await click(refreshMonitors());
  assert(hotkeyTarget() === null && find(".record-button").disabled, "An unknown path matched a known monitor");
}, {
  setup: () => mock.handlers.set("list_monitors", () => [
    { index: 1, name: "Monitor", width: 1920, height: 1080, devicePath: "" },
  ]),
});

await test("Linux monitor selection sends no Windows expectation", async () => {
  await click(find(".record-button"));
  assert(!("expectedMonitor" in argsOf("set_hotkey_target")[0]) && !("expectedMonitor" in argsOf("start_recording")[0]),
    "Linux sent a Windows monitor expectation");
}, { setup: () => { mock.platform = "Linux x86_64"; } });

await test("refreshing monitors keeps a connected selection and returns focus", async () => {
  await chooseMonitor(1);
  const refresh = deferred();
  mock.handlers.set("list_monitors", () => refresh.promise);
  await click(refreshMonitors());
  assert(find("fieldset.target").disabled, "Refresh did not disable the target controls");
  await frame();
  assert(document.activeElement !== refreshMonitors(), "Focus was not lost during refresh");
  refresh.resolve(monitorSizes([2, 1280, 720], [3, 800, 600])());
  await settle();
  assert(document.activeElement === refreshMonitors(), "Refresh lost keyboard focus");
  assert(same(hotkeyTarget(), { kind: "monitor", monitor_index: 2 }), "Refresh changed the selected monitor");
  assert(monitorPicker().selectedOptions[0].textContent.includes("1280 × 720"), "Monitor size is stale");
  assert(monitorPicker().options.length === 2, "Monitor list is stale");
}, { setup: twoMonitors });

await test("refreshing after a monitor is removed requires a new selection", async () => {
  await chooseMonitor(1);
  mock.handlers.set("list_monitors", monitorSizes([1, 1920, 1080]));
  await click(refreshMonitors());
  assert(monitorPicker().selectedOptions[0]?.textContent.trim() === "Select a monitor to record", "Missing selection prompt");
  assert(hotkeyTarget() === null && find(".record-button").disabled, "Another monitor was selected silently");
  await click(modeRadio("region"));
  assert(regionButton().disabled, "Region selection enabled without a monitor");
  await chooseMonitor(1);
  await click(modeRadio("monitor"));
  assert(same(hotkeyTarget(), { kind: "monitor", monitor_index: 1 }) && !find(".record-button").disabled, "Cannot select the remaining monitor");
}, { setup: twoMonitors });

for (const [change, name, width, kept] of [
  ["another monitor takes its number", "Dock", 1920, false],
  ["only its size changes", "Monitor 1", 1600, true],
]) {
  await test(`refreshing monitors ${kept ? "keeps" : "clears"} the selection and region when ${change}`, async () => {
    await click(modeRadio("region"));
    mock.handlers.set("select_region", () => firstRegion);
    await click(regionButton());
    await click(modeRadio("monitor"));
    mock.handlers.set("list_monitors", () => [{ index: 1, name, width, height: 1080 }]);
    await click(refreshMonitors());
    assert(same(hotkeyTarget(), kept ? { kind: "monitor", monitor_index: 1 } : null), "Wrong monitor after refresh");
    if (!kept) {
      assert(monitorPicker().selectedOptions[0]?.textContent.trim() === "Select a monitor to record", "Missing selection prompt");
      await chooseMonitor(1);
    }
    await click(modeRadio("region"));
    assert(same(hotkeyTarget(), kept ? { kind: "region", ...firstRegion } : null), "Wrong region after refresh");
  }, { setup: twoMonitors });
}

await test("a failed monitor refresh keeps the list and shows the error", async () => {
  mock.handlers.set("list_monitors", () => Promise.reject("Could not get the monitor list: denied"));
  await click(refreshMonitors());
  assert(find('[role="alert"]')?.textContent === "Could not get the monitor list: denied", "Refresh failure missing");
  assert(same(hotkeyTarget(), { kind: "monitor", monitor_index: 1 }), "Refresh failure lost the selection");
});

await test("a display refresh reapplies the confirmed region even when its selection stays the same", async () => {
  await click(modeRadio("region"));
  mock.handlers.set("select_region", () => firstRegion);
  await click(regionButton());
  const writes = argsOf("set_hotkey_target").length;
  await click(refreshMonitors());
  assert(argsOf("set_hotkey_target").length === writes + 1 &&
    same(hotkeyTarget(), { kind: "region", ...firstRegion }), "The refresh did not reapply the region to the guide");
});

for (const [change, sizes, kept] of [
  ["still fits", [[1, 1380, 920], [2, 2560, 1440]], true],
  ["is too wide", [[1, 1378, 920], [2, 2560, 1440]], false],
  ["is too tall", [[1, 1380, 918], [2, 2560, 1440]], false],
  ["lost its monitor", [[2, 2560, 1440]], false],
]) {
  await test(`refreshing monitors ${kept ? "keeps" : "drops"} a region that ${change}`, async () => {
    await click(modeRadio("region"));
    mock.handlers.set("select_region", () => firstRegion);
    await click(regionButton());
    mock.handlers.set("list_monitors", monitorSizes(...sizes));
    await click(refreshMonitors());
    // A region of a monitor that comes back must not return either.
    twoMonitors();
    await click(refreshMonitors());
    if (monitorPicker().value !== "1") await chooseMonitor(1);
    assert(same(hotkeyTarget(), kept ? { kind: "region", ...firstRegion } : null), "Wrong region after refresh");
    assert(find(".record-button").disabled === !kept, "Wrong recording state after refresh");
  }, { setup: twoMonitors });
}

await test("CLI overrides appear only during the recording", async () => {
  const summary = () => find(".summary").textContent;
  const original = summary();
  mock.status = { ...idle, recording: true, settings: {
    codec: "hevc", video_bitrate_kbps: 7100, fps: 30,
    with_audio: false, with_cursor: false, with_input_log: true,
  } };
  await poll();
  assert(summary() === "HEVC · 7100 kbps · 30fps · Audio off · Cursor off · Input log", summary());
  mock.status = { ...mock.status, elapsed_ms: 75123, settings: {
    ...mock.status.settings, with_audio: true, audio_bitrate_kbps: 96,
  } };
  await poll();
  assert(summary().includes("Audio on (96 kbps)"), summary());
  assert(find(".elapsed").textContent === "01:15", "Did not pick up an ongoing CLI recording");
  mock.status = { ...mock.status, elapsed_ms: 1200, settings: {
    ...mock.status.settings, codec: "lossless", video_bitrate_kbps: null, audio_bitrate_kbps: null,
  } };
  await poll();
  assert(!summary().includes("kbps"), summary());
  assert(find(".elapsed").textContent === "00:01", "Timer carried over between recordings");
  mock.status = { ...idle };
  await poll();
  assert(summary() === original, "Overrides leaked into the next recording");
});

await test("an empty X11 window list cannot leave a desktop hotkey active", async () => {
  assert(same(hotkeyTarget(), { kind: "monitor", monitor_index: 1 }), "Missing monitor target");
  await click(modeRadio("window"));
  assert(find(".record-button").disabled, "No window is selectable");
  assert(hotkeyTarget() === null, "A hotkey would record the previous monitor");
  await click(modeRadio("monitor"));
  assert(same(hotkeyTarget(), { kind: "monitor", monitor_index: 1 }), "Cannot reselect the monitor");
}, { setup: () => {
  mock.platform = "Linux x86_64";
  mock.handlers.set("list_windows", () => []);
} });

const windowOnlySession = () => {
  mock.platform = "Linux x86_64";
  mock.handlers.set("list_monitors", () => []);
};

const monitorListError = "Could not get the monitor list: denied";
const windowListError = "Could not get the window list: denied";
const failMonitorList = () => Promise.reject(monitorListError);
const failWindowList = () => Promise.reject(windowListError);
const targetListCalls = () => mock.calls.filter((command) => command === "list_monitors" || command === "list_windows");

await test("startup finds usable windows after a failed Linux monitor query", async () => {
  assert(same(targetListCalls(), ["list_monitors", "list_windows"]), "Startup skipped a list or changed request order");
  assert(modeRadio("monitor")?.checked && !find(".target-hint"), "A monitor error triggered window-only mode");
  assert(same(alerts(), [monitorListError]) && hotkeyTarget() === null, "Missing monitor error or unexpected target");

  // The switch normally reloads the windows. Reject it to check that startup loaded them.
  mock.handlers.set("list_windows", failWindowList);
  await click(modeRadio("window"));
  const target = { kind: "window", hwnd: 42 };
  assert(same(hotkeyTarget(), target), "Startup did not load a selectable window");
  await click(find(".record-button"));
  assert(same(argsOf("start_recording")[0]?.target, target), "Recording did not use the window found at startup");
}, {
  setup: () => {
    mock.platform = "Linux x86_64";
    mock.handlers.set("list_monitors", failMonitorList);
  },
  ready: () => find("fieldset.target")?.disabled === false,
});

for (const [failed, error, reject] of [
  ["monitor", monitorListError, failMonitorList],
  ["window", windowListError, failWindowList],
]) {
  for (const action of ["record", "refresh"]) {
    await test(`the failed ${failed} list is still explained after ${action} in another mode`, async () => {
      assert(same(alerts(), failed === "monitor" ? [error] : []), "Startup showed the wrong error");
      if (failed === "monitor") await click(modeRadio("window"));
      if (action === "record") {
        await click(find(".record-button"));
        await click(find(".record-button"));
        assert(find(".saved")?.title === savedFile, "Recording in the other mode failed");
      } else {
        await click(find(".refresh"));
      }
      assert(!alerts().length, "An unrelated list failure was reported");
      await click(modeRadio(failed));
      assert(find("#" + failed).disabled && same(alerts(), [error]), "The unresolved list failure disappeared");
      mock.handlers.delete(`list_${failed}s`);
      await click(find(".refresh"));
      assert(!find("#" + failed).disabled && !alerts().length, "The list failure survived recovery");
    }, {
      setup: () => mock.handlers.set(`list_${failed}s`, reject),
      ready: () => find("fieldset.target")?.disabled === false,
    });
  }
}

await test("a new recording in a window-only session dismisses both refresh failures", async () => {
  mock.handlers.set("list_monitors", failMonitorList);
  mock.handlers.set("list_windows", failWindowList);
  await click(find(".refresh"));
  assert(same(alerts(), [windowListError]), "Wrong active failure");
  await click(find(".record-button"));
  assert(mock.status.recording && !alerts().length, "Start showed another failure");
}, { setup: windowOnlySession });

await test("startup prefers the monitor error when both target queries fail", async () => {
  assert(same(targetListCalls(), ["list_monitors", "list_windows"]), "Startup did not try both lists");
  assert(same(alerts(), [monitorListError]), `Wrong startup errors: ${alerts()}`);
  assert(find(".record-button").disabled && hotkeyTarget() === null, "A failed list supplied a target");
  mock.handlers.delete("list_monitors");
  await click(refreshMonitors());
  assert(!alerts().length && same(hotkeyTarget(), { kind: "monitor", monitor_index: 1 }), "The monitor could not recover on its own");
  assert(same(targetListCalls(), ["list_monitors", "list_windows", "list_monitors"]), "Monitor refresh retried an unrelated list");
}, {
  setup: () => {
    mock.handlers.set("list_monitors", failMonitorList);
    mock.handlers.set("list_windows", failWindowList);
  },
  ready: () => find("fieldset.target")?.disabled === false,
});

{
  const list = deferred();
  await test("a window-only session says that no window is open only after the first answer", async () => {
    const label = () => find("#window").textContent;
    assert(!label().includes("No windows found"), "The empty list was reported before the answer");
    list.resolve([]);
    await settle();
    assert(label().includes("No windows found"), "The empty list was not reported");
  }, {
    setup: () => {
      windowOnlySession();
      mock.handlers.set("list_windows", () => list.promise);
    },
    ready: () => mock.calls.includes("list_windows"),
  });
}

await test("a window-only Linux session starts with a recordable X11 window", async () => {
  const picker = find("#window");
  assert(picker && !picker.disabled, "Window selection is unavailable");
  assert(!modeRadio("monitor") && !modeRadio("region"), "Desktop modes remain available");
  assert(find(".target-hint").textContent.trim() === "This session can record X11 windows.", "Session guidance missing");
  picker.focus();
  assert(document.activeElement === picker, "Window picker cannot take keyboard focus");
  const target = { kind: "window", hwnd: 42 };
  assert(same(hotkeyTarget(), target), "The hotkey did not select the X11 window");
  await click(find(".record-button"));
  assert(same(argsOf("start_recording")[0]?.target, target), "Recording did not use the selected X11 window");
}, { setup: windowOnlySession });

await test("a window-only refresh tries both lists and keeps each until its replacement succeeds", async () => {
  const refresh = () => find('button[aria-label="Refresh window list"]');
  const target = { kind: "window", hwnd: 42 };
  mock.handlers.set("list_monitors", failMonitorList);
  mock.handlers.set("list_windows", failWindowList);
  await click(refresh());
  assert(same(targetListCalls().slice(-2), ["list_monitors", "list_windows"]), "Refresh did not try both lists in order");
  assert(same(alerts(), [windowListError]), `Wrong refresh errors: ${alerts()}`);
  assert(!modeRadio("monitor") && same(hotkeyTarget(), target) && document.activeElement === refresh(),
    "A failed refresh changed the mode, selection or focus");

  mock.handlers.set("list_windows", () => [{ hwnd: 42, title: "Renamed" }, { hwnd: 43, title: "New" }]);
  await click(refresh());
  assert(find("#window").options.length === 2 && find("#window").selectedOptions[0]?.textContent.trim() === "Renamed",
    "Monitor failure hid the updated windows");
  assert(same(alerts(), [monitorListError]) && same(hotkeyTarget(), target), "Wrong error or target after the windows recovered");

  mock.handlers.set("list_monitors", monitorSizes([7, 1920, 1080]));
  mock.handlers.set("list_windows", failWindowList);
  await click(refresh());
  assert(modeRadio("window")?.checked && modeRadio("monitor") && find("#window").options.length === 2,
    "The monitor recovery changed the mode or lost the window list");
  assert(same(alerts(), [windowListError]) && same(hotkeyTarget(), target) && document.activeElement === refresh(),
    "Window failure changed the error, target or focus");
  await click(modeRadio("monitor"));
  assert(same(hotkeyTarget(), { kind: "monitor", monitor_index: 7 }), "The recovered monitor cannot be recorded");
}, { setup: windowOnlySession });

await test("a window-only Linux session offers monitors once a refresh finds one", async () => {
  mock.handlers.set("list_monitors", monitorSizes([7, 1920, 1080]));
  await click(find(".refresh"));
  assert(modeRadio("window")?.checked && modeRadio("monitor") && !find(".target-hint"), "Monitor modes stayed hidden");
  assert(document.activeElement === find(".refresh"), "Refresh lost keyboard focus");
  assert(same(hotkeyTarget(), { kind: "window", hwnd: 42 }), "Refresh changed the selected window");
  await click(modeRadio("monitor"));
  assert(same(hotkeyTarget(), { kind: "monitor", monitor_index: 7 }), "The new monitor cannot be recorded");
}, { setup: windowOnlySession });

await test("Linux switches to current windows when a refresh finds no monitor", async () => {
  mock.handlers.set("list_monitors", () => []);
  mock.handlers.set("list_windows", () => [{ hwnd: 42, title: "Window" }, { hwnd: 43, title: "New" }]);
  await click(refreshMonitors());
  assert(find("#window")?.options.length === 2 && !modeRadio("monitor"), "Window-only selection missing or stale");
  assert(document.activeElement === find('button[aria-label="Refresh window list"]'), "Refresh lost keyboard focus");
  assert(same(hotkeyTarget(), { kind: "window", hwnd: 42 }), "The removed monitor is still the hotkey target");
}, { setup: () => { mock.platform = "Linux x86_64"; } });

await test("losing all monitors keeps the previous windows if the window query fails", async () => {
  mock.handlers.set("list_monitors", () => []);
  mock.handlers.set("list_windows", failWindowList);
  await click(refreshMonitors());
  assert(!modeRadio("monitor") && find("#window")?.options.length === 1, "The last window list was lost");
  assert(same(alerts(), [windowListError]), "The window query failure was hidden");
  assert(same(hotkeyTarget(), { kind: "window", hwnd: 42 }), "Hotkey kept the removed monitor");
  assert(document.activeElement === find('button[aria-label="Refresh window list"]'), "Refresh lost keyboard focus");
}, { setup: () => { mock.platform = "Linux x86_64"; } });

await test("an empty window-only session explains how to refresh and clears its hotkey", () => atAppSize(320, 200, async (app) => {
  assert(document.documentElement.lang === "ja", "Japanese language was not applied");
  const hint = find(".target-hint");
  assert(hint.textContent.trim() === "X11 アプリを開いてから、ウィンドウ一覧を更新してください。", "Localized empty guidance missing");
  assert(hint.scrollWidth <= hint.clientWidth && app.scrollWidth === app.clientWidth, "Window-only guidance scrolls sideways");
  assert(find("#window").disabled && find(".record-button").disabled, "Empty window-only session enabled recording");
  assert(hotkeyTarget() === null, "Empty session did not clear the hotkey target");

  const button = find('button[aria-label="ウィンドウ一覧を更新"]');
  mock.handlers.set("list_windows", () => [{ hwnd: 94, title: "X11 Test" }]);
  await click(button);
  assert(document.activeElement === button, "Window-only refresh lost keyboard focus");
  assert(!find("#window").disabled && !find(".record-button").disabled, "Refreshed window is unavailable");
  assert(same(hotkeyTarget(), { kind: "window", hwnd: 94 }), "Refreshed window did not become the hotkey target");

  mock.handlers.set("list_windows", () => []);
  await click(button);
  assert(find(".record-button").disabled && hotkeyTarget() === null, "The closed window remained a recording target");
}), {
  setup: () => {
    windowOnlySession();
    mock.settings.language = "ja";
    mock.handlers.set("list_windows", () => []);
  },
  ready: () => find("fieldset.target")?.disabled === false,
});

const surface = () => find(".overlay");
const toolbarButton = (label) => [...document.querySelectorAll(".toolbar button")].find((b) => b.textContent.trim() === label);
const finishes = () => argsOf("finish_region_select").map((args) => args.region);
const pointer = (target, type, x, y, options = {}) => target.dispatchEvent(new PointerEvent(type, {
  bubbles: true, cancelable: true, composed: true, pointerId: 1, pointerType: "mouse", isPrimary: true,
  button: type === "pointermove" ? -1 : 0, buttons: type === "pointerup" ? 0 : 1, clientX: x, clientY: y, ...options,
}));
function keyEvent(target, type, key, modifiers = {}) {
  const event = new KeyboardEvent(type, { key, bubbles: true, cancelable: true, ...modifiers });
  target.dispatchEvent(event);
  return event;
}
const hold = async (key, modifiers) => {
  const event = keyEvent(document.activeElement, "keydown", key, modifiers);
  await settle();
  return event;
};
async function release(key, target = document.activeElement) {
  const event = keyEvent(target, "keyup", key);
  await settle();
  return event;
}
// Press on whatever a real pointer would hit, then move and release on the capturing overlay.
async function drag([x0, y0], [x1, y1]) {
  const target = document.elementFromPoint(x0, y0);
  pointer(target, "pointerdown", x0, y0);
  await settle();
  pointer(surface(), "pointermove", (x0 + x1) / 2, (y0 + y1) / 2);
  pointer(surface(), "pointermove", x1, y1);
  pointer(surface(), "pointerup", x1, y1);
  await settle();
  return target;
}
async function pressOn(target, key, modifiers = {}) {
  keyEvent(target, "keydown", key, modifiers);
  keyEvent(target, "keyup", key, modifiers);
  await settle();
}
function press(key, modifiers) {
  return pressOn(document.activeElement, key, modifiers);
}
// The drawn rectangle (converted back to physical pixels) and the badge must both match.
function assertSelection(expected, label) {
  const rect = find(".selection")?.getBoundingClientRect();
  assert(rect, `${label}: no selection drawn`);
  const drawn = [rect.left, rect.top, rect.width, rect.height].map((v) => v * window.devicePixelRatio);
  const wanted = [expected.x, expected.y, expected.width, expected.height];
  assert(drawn.every((v, i) => Math.abs(v - wanted[i]) < 0.1), `${label}: drawn ${drawn} expected ${wanted}`);
  const badge = find(".badge")?.textContent.trim();
  assert(badge === `${expected.width} × ${expected.height}`, `${label}: badge ${badge}`);
}
// query is the overlay URL's search string, which the app uses to pass the display's physical size.
const overlayTest = (name, run, ratio = 1, query = () => "", forcedOnly = false) => test(name, run, {
  view: RegionPage, forcedOnly,
  setup: () => {
    Object.defineProperty(window, "devicePixelRatio", { configurable: true, get: () => ratio });
    const search = query();
    if (search) history.replaceState(null, "", `${location.pathname}?${search}`);
  },
  ready: () => document.activeElement === surface() && innerWidth >= 600 && innerHeight >= 450,
});
// Confirm with Enter and return the single payload sent.
async function confirmed() {
  await press("Enter");
  const sent = finishes();
  assert(sent.length === 1 && sent[0], `Wrong confirmations: ${JSON.stringify(sent)}`);
  return sent[0];
}
function assertEvenWithin(region, maxX, maxY, label) {
  const { x, y, width, height } = region;
  assert(width % 2 === 0 && height % 2 === 0, `${label}: odd size ${width} × ${height}`);
  assert(width >= 2 && height >= 2, `${label}: empty size ${width} × ${height}`);
  assert(x >= 0 && y >= 0 && x + width <= maxX && y + height <= maxY, `${label}: ${JSON.stringify(region)} outside ${maxX} × ${maxY}`);
}

const japaneseSettings = () => { mock.settings.language = "ja"; };

async function atAppSize(width, height, run) {
  const app = find("#app");
  const style = app.getAttribute("style");
  Object.assign(app.style, { width: `${width}px`, height: `${height}px` });
  try {
    await run(app);
  } finally {
    if (style === null) app.removeAttribute("style");
    else app.setAttribute("style", style);
  }
}

function visibleBox(element, bounds, label) {
  assert(element, `${label} is missing`);
  const box = element.getBoundingClientRect();
  // Scrolling can leave an element that just fits at a sub-pixel position.
  const fits = Math.max(
    bounds.left - box.left, box.right - bounds.right, bounds.top - box.top, box.bottom - bounds.bottom,
  ) < 1;
  assert(box.width > 0 && box.height > 0 && fits && getComputedStyle(element).visibility === "visible",
    `${label} is clipped: ${JSON.stringify(box)} within ${JSON.stringify(bounds)}`);
  return box;
}

await test("the visibility check allows a sub-pixel scroll position but not a clipped pixel", () => {
  const { left, right, top, bottom } = find(".record-button").getBoundingClientRect();
  const clippedBy = (pixels) => {
    try { visibleBox(find(".record-button"), { left, right, top: top + pixels, bottom }, "Button"); return false; }
    catch { return true; }
  };
  assert(!clippedBy(0.34), "A sub-pixel position counts as clipped");
  assert(clippedBy(1), "A clipped pixel is accepted");
});

const overlap = (a, b) => a.left < b.right && a.right > b.left && a.top < b.bottom && a.bottom > b.top;
const belowCaption = (app) => {
  const bounds = app.getBoundingClientRect();
  const { left, right, bottom } = bounds;
  const caption = visibleBox(find(".titlebar"), bounds, "Window caption");
  return { left, right, top: caption.bottom, bottom };
};

const bitrateText = {
  en: {
    custom: "Custom", label: "Video bitrate (kbps)", apply: "Apply", lossless: "No quality loss",
    range: "Enter a whole number from 500 to 200000.",
    refusal: "The video bitrate must be from 500 to 200000 kbps",
  },
  ja: {
    custom: "カスタム", label: "映像ビットレート (kbps)", apply: "適用", lossless: "画質劣化なし",
    range: "500～200000 の整数を入力してください。",
    refusal: "映像ビットレートは 500～200000 kbps にしてください。",
  },
};
const bitrate = () => find("#video-bitrate");
const bitrateApply = () => bitrate().form.querySelector("button");
const updates = () => argsOf("update_settings");

async function oneSettingsSave(action) {
  const before = updates().length;
  await action();
  const sent = updates().slice(before);
  assert(sent.length === 1, `Expected one settings save, got ${sent.length}`);
  return sent[0].settings;
}

async function editBitrate(value) {
  const input = bitrate();
  input.focus();
  input.value = value;
  input.dispatchEvent(new Event("input", { bubbles: true }));
  await settle();
}

async function submitBitrate() {
  bitrate().form.requestSubmit();
  await settle();
}

function checkBitrateError(expected) {
  const input = bitrate();
  const error = find("#video-bitrate-error");
  assert(input.getAttribute("aria-invalid") === String(!!expected), "Wrong bitrate validity");
  if (expected) {
    assert(error?.getClientRects().length && error.textContent.trim() === expected, "Bitrate error missing or wrong");
    assert(input.getAttribute("aria-describedby") === error.id, "Bitrate error is not linked to the field");
  } else {
    assert(!error && !input.hasAttribute("aria-describedby"), "Unexpected bitrate error or description");
  }
}

async function checkBitratePresets(language) {
  await click(gear(language));
  const select = find("#preset");
  assert(select.value === "standard" && !bitrate(), "Unexpected initial quality");
  for (const [codec, low, standard, high] of [["h264", 8000, 15000, 30000], ["hevc", 5000, 10000, 20000]]) {
    if (find("#codec").value !== codec) await changeSelect("#codec", codec);
    for (const [preset, kbps] of [["low", low], ["standard", standard], ["high", high]]) {
      if (select.value !== preset) await changeSelect("#preset", preset);
      const custom = await oneSettingsSave(() => changeSelect("#preset", "custom"));
      assert(custom.codec === codec && custom.preset === preset && custom.video_bitrate_kbps === kbps,
        `Wrong Custom save for ${codec} ${preset}`);
      assert(select.value === "custom" && select.selectedOptions[0].textContent.trim() === bitrateText[language].custom,
        "Custom choice missing or not localized");
      assert(bitrate()?.value === String(kbps), `Wrong prefill for ${codec} ${preset}`);
      const named = await oneSettingsSave(() => changeSelect("#preset", preset));
      assert(named.preset === preset && !("video_bitrate_kbps" in named), `${preset} kept a custom bitrate`);
      assert(select.value === preset && !bitrate(), `${preset} left the field visible`);
    }
  }
}

async function checkBitrateCommit(language, via) {
  await click(gear(language));
  const input = bitrate();
  const text = bitrateText[language];
  assert(find("#preset").value === "custom" && input?.value === "12000", "Saved custom bitrate missing");
  assert(input.type === "number" && input.inputMode === "numeric" && input.min === "500" &&
    input.max === "200000" && input.step === "1" && input.form.noValidate, "Wrong bitrate input constraints");
  assert(input.labels[0].textContent.trim() === text.label, "Wrong bitrate label");
  assert(bitrateApply().type === "submit" && bitrateApply().textContent.trim() === text.apply, "Wrong Apply button");
  await editBitrate("30000");
  input.blur();
  await settle();
  assert(!updates().length, "Editing or leaving the bitrate applied the draft");
  const other = await oneSettingsSave(() => changeSelect("#codec", "hevc"));
  assert(other.video_bitrate_kbps === 12000 && input.value === "30000", "Changing codec lost or sent the draft");
  input.focus();
  const commit = via === "form submission" ? submitBitrate : () => click(bitrateApply());
  const sent = await oneSettingsSave(commit);
  assert(sent.video_bitrate_kbps === 30000 && input.value === "30000", "Commit did not apply 30000 kbps");
  checkBitrateError();
  await commit();
  assert(updates().length === 2, "Unchanged bitrate was saved again");
}

async function checkBitrateValidation(language) {
  await click(gear(language));
  const { range } = bitrateText[language];
  for (const value of ["", "499", "200001", "12.5"]) {
    const before = updates().length;
    await editBitrate(value);
    checkBitrateError();
    await click(bitrateApply());
    assert(updates().length === before, `Invalid bitrate sent: ${value}`);
    assert(bitrate().value === value && document.activeElement === bitrate(), "Invalid entry or focus lost");
    checkBitrateError(range);
    if (value === "499") {
      const sent = await oneSettingsSave(() => changeSelect("#fps", "30"));
      assert(sent.video_bitrate_kbps === 12000 && bitrate().value === value, "Frame rate change lost or sent the invalid entry");
      checkBitrateError(range);
    }
    await editBitrate("12000");
    checkBitrateError();
  }
  await submitBitrate();
  assert(updates().length === 1, "Correcting the entry to the saved value caused a save");
}

async function checkBitrateRefusals(language) {
  await click(gear(language));
  const refuse = async (action) => {
    mock.handlers.set("update_settings", () => Promise.reject(bitrateText.en.refusal));
    await oneSettingsSave(action);
    assert(find('.settings-errors > [role="alert"]')?.textContent === bitrateText[language].refusal,
      "Missing or untranslated bitrate refusal");
    mock.handlers.delete("update_settings");
  };
  await refuse(() => changeSelect("#preset", "custom"));
  assert(find("#preset").value === "standard" && !bitrate(), "Refused Custom choice stayed selected");
  await changeSelect("#preset", "custom");
  await editBitrate("30000");
  await refuse(submitBitrate);
  assert(find("#preset").value === "custom" && bitrate()?.value === "15000", "Refused bitrate stayed in the field");
  await refuse(() => changeSelect("#preset", "low"));
  assert(find("#preset").value === "custom" && bitrate()?.value === "15000", "Refused preset lost the saved bitrate");
  await editBitrate("499");
  await submitBitrate();
  checkBitrateError(bitrateText[language].range);
  await refuse(() => changeSelect("#fps", "30"));
  assert(bitrate().value === "15000", "Reload after a refused save kept the invalid draft");
  checkBitrateError();
}

async function checkBitrateDraft(language) {
  await click(gear(language));
  await editBitrate("30000");
  await click(find(".hotkey-capture"));
  await press("r", { code: "KeyR", keyCode: 82, ctrlKey: true, altKey: true });
  assert(mock.settings.hotkey === "Ctrl+Alt+KeyR" && bitrate().value === "30000", "Hotkey change lost the draft");
  mock.handlers.set("update_settings", () => Promise.reject("Save failed"));
  await changeLanguage(language === "en" ? "ja" : "en");
  assert(find("#language").value === language && bitrate().value === "30000", "Language rollback lost the draft");
  assert(updates().length === 1 && updates()[0].settings.video_bitrate_kbps === 12000, "Draft was sent");

  const save = deferred();
  mock.handlers.set("update_settings", () => save.promise);
  await changeSelect("#fps", "30");
  assert(bitrate().matches(":disabled") && bitrateApply().matches(":disabled"), "Pending save left bitrate enabled");
  await submitBitrate();
  save.resolve(hotkeyStatus());
  await settle();
  assert(updates().length === 2 && bitrate().value === "30000", "Disabled form committed the draft");
}

async function checkBitrateSummary(language) {
  const quality = () => find(".summary").textContent.split(" · ")[1];
  assert(quality() === "30000 kbps", "Summary omitted the saved bitrate");
  await click(gear(language));
  await editBitrate("12000");
  await click(gear(language));
  assert(quality() === "30000 kbps", "Summary used the draft");
  await click(gear(language));
  assert(bitrate().value === "12000", "Navigation lost the draft");
  const sent = await oneSettingsSave(() => changeSelect("#codec", "lossless"));
  assert(sent.video_bitrate_kbps === 30000 && find("#preset").value === "custom", "Lossless lost the Custom choice");
  assert([find("#preset"), bitrate(), bitrateApply()].every((control) => control.matches(":disabled")),
    "Lossless left quality controls enabled");
  await submitBitrate();
  assert(updates().length === 1, "Lossless allowed a bitrate commit");
  await click(gear(language));
  assert(quality() === bitrateText[language].lossless, "Lossless summary showed a bitrate");
}

async function checkBitrateLayout(app, language) {
  await click(gear(language));
  await editBitrate("499");
  await submitBitrate();
  checkBitrateError(bitrateText[language].range);
  const content = find(".content");
  const bounds = visibleBox(content, belowCaption(app), "Settings content");
  for (const container of [app, content, find(".settings-page"), find("fieldset.settings")]) {
    assert(container.scrollWidth <= container.clientWidth, "Settings scroll sideways");
  }
  const controls = [
    find("#codec"), find("#preset"), find("#fps"), bitrate().labels[0], bitrate(), bitrateApply(),
    find("#video-bitrate-error"), find('label[for="save-dir"]'), find("#save-dir"),
  ];
  for (const control of controls) {
    control.scrollIntoView({ block: "center" });
    visibleBox(control, bounds, control.id || control.textContent.trim());
  }
  // Compare all boxes at the same scroll position.
  const boxes = controls.map((control) => control.getBoundingClientRect());
  for (const [index, box] of boxes.entries()) {
    assert(!boxes.slice(index + 1).some((other) => overlap(box, other)),
      `Settings overlap at ${controls[index].id || controls[index].textContent.trim()}`);
  }
  assert(bitrate().getBoundingClientRect().top >= find(".encoding-fields").getBoundingClientRect().bottom,
    "Bitrate field must be below the encoding controls");
}

for (const language of ["en", "ja"]) {
  const setup = () => { mock.settings.language = language; };
  const custom = { setup: () => { setup(); mock.settings.video_bitrate_kbps = 12000; } };
  await test(`Custom starts at each preset's bitrate in ${language}`, () => checkBitratePresets(language), { setup });
  for (const via of ["form submission", "apply button click"]) {
    await test(`bitrate applies once through ${via} in ${language}`, () => checkBitrateCommit(language, via), custom);
  }
  await test(`bitrate errors follow commit and correction in ${language}`, () => checkBitrateValidation(language), custom);
  await test(`refused quality changes restore saved settings in ${language}`, () => checkBitrateRefusals(language), { setup });
  await test(`hotkey and language rollback preserve the bitrate draft in ${language}`, () => checkBitrateDraft(language), custom);
  await test(`summary shows the applied bitrate or lossless in ${language}`, () => checkBitrateSummary(language), {
    setup: () => { setup(); mock.settings.video_bitrate_kbps = 30000; },
  });
  for (const [width, height] of [[320, 200], [420, 336]]) {
    await test(`bitrate controls fit at ${width} × ${height} in ${language}`, () =>
      atAppSize(width, height, (app) => checkBitrateLayout(app, language)), custom);
  }
}

await test("a refused bitrate entry scrolls its error into view", () => atAppSize(320, 200, async () => {
  await click(gear());
  await editBitrate("1");
  bitrate().scrollIntoView({ block: "end" });
  await submitBitrate();
  visibleBox(find("#video-bitrate-error"), find(".content").getBoundingClientRect(), "Bitrate error");
}), { setup: () => { mock.settings.video_bitrate_kbps = 12000; } });

await test("the hint for a new hotkey is in view", () => atAppSize(320, 200, async () => {
  await click(gear());
  const button = find(".hotkey-capture");
  button.scrollIntoView({ block: "end" });
  await click(button);
  visibleBox(find("#hotkey-status"), find(".content").getBoundingClientRect(), "Hotkey hint");
}));

await test("a new result scrolls into view once unless the focus is elsewhere", () => atAppSize(320, 200, async () => {
  const content = find(".content");
  const button = find(".record-button");
  const shown = (selector) => visibleBox(find(selector), content.getBoundingClientRect(), selector);
  const staysAtTop = async (label) => {
    content.scrollTop = 0;
    await poll();
    assert(content.scrollTop === 0, label);
  };
  mock.handlers.set("start_recording", () => Promise.reject("Could not create the save folder: denied"));
  await click(button);
  shown(".error");
  await staysAtTop("A poll scrolled to the same start error again");

  mock.handlers.set("start_recording", () => failMockStart("Start failed"));
  for (const attempt of ["first", "second"]) {
    content.scrollTop = 0;
    await click(button);
    shown(".error");
    await staysAtTop(`A poll scrolled to the ${attempt} failure again`);
  }
  // The same failure of a start by hotkey, which does not clear the first one.
  failMockStart("Start failed");
  await poll();
  shown(".error");

  mock.handlers.delete("start_recording");
  await click(button);
  await click(button);
  shown(".saved");
  await staysAtTop("A poll scrolled to the same saved file again");

  button.blur();
  mock.handlers.set("recording_status", () => Promise.reject("denied"));
  await poll();
  shown(".error");
  await staysAtTop("A repeated status error scrolled again");
  mock.handlers.delete("recording_status");
  await staysAtTop("The end of an error scrolled to the older result");

  find("#monitor").focus();
  startMockRecording();
  completeMockRecording({ saved_path: savedFile + ".mp4" });
  await staysAtTop("A result scrolled the page away from the focused control");
  assert(find(".saved").title === savedFile + ".mp4", "The new result is missing");
}));

for (const [width, height] of [[320, 200], [420, 336]]) {
  await test(`the selected region details fit at ${width} × ${height}`, () => atAppSize(width, height, async (app) => {
    await click(modeRadio("region"));
    mock.handlers.set("select_region", () => firstRegion);
    await click(regionButton());
    const content = find(".content");
    const summary = find(".region-summary");
    assert(summary?.textContent.includes("1280 × 720"), "Selected region details missing");
    summary.scrollIntoView({ block: "nearest" });
    visibleBox(summary, content.getBoundingClientRect(), "Selected region details");
    assert(summary.scrollWidth <= summary.clientWidth && summary.scrollHeight <= summary.clientHeight,
      "Selected region details are truncated");
    assert(app.scrollWidth === app.clientWidth && content.scrollWidth === content.clientWidth, "Recorder scrolls sideways");
  }));
}

for (const language of ["en", "ja"]) {
  await test(`region and refresh controls fit side by side in ${language}`, () => atAppSize(320, 200, async (app) => {
    await click(modeRadio("region"));
    const refresh = find(".refresh");
    assert(refresh?.getAttribute("aria-label") === (language === "ja" ? "モニター一覧を更新" : "Refresh monitor list") &&
      refresh.title === refresh.getAttribute("aria-label"), "Wrong refresh name");
    const content = find(".content");
    refresh.scrollIntoView({ block: "nearest" });
    const boxes = [monitorPicker(), regionButton(), refresh].map((control) =>
      visibleBox(control, content.getBoundingClientRect(), control.id || control.textContent.trim() || "Refresh"));
    assert(boxes[0].width >= 64 && !overlap(boxes[0], boxes[1]) && !overlap(boxes[1], boxes[2]), "Region controls are cramped");
    assert(app.scrollWidth === app.clientWidth && content.scrollWidth === content.clientWidth, "Recorder scrolls sideways");
    mock.handlers.set("select_region", () => firstRegion);
    await click(regionButton());
    const label = language === "ja" ? "範囲を調整" : "Adjust region";
    assert(regionButton().textContent.trim() === label, "Adjustment action missing in the selected language");
    visibleBox(regionButton(), content.getBoundingClientRect(), label);
  }), { setup: () => { mock.settings.language = language; } });
}

await test("a focused target fits and recording controls stay visible while content scrolls", () =>
  atAppSize(320, 200, async (app) => {
    await click(modeRadio("region"));
    mock.handlers.set("select_region", () => firstRegion);
    await click(regionButton());
    const content = find(".content");
    const picker = find("#monitor");
    content.scrollTop = content.scrollHeight;
    picker.focus();
    await frame();
    assert(document.activeElement === picker, "Target picker did not take focus");
    const area = belowCaption(app);
    const target = visibleBox(picker, content.getBoundingClientRect(), "Focused target picker");
    const start = visibleBox(find(".record-button"), area, "Start recording button");
    assert(!overlap(target, start), "Start button covers the focused target picker");
    await click(find(".record-button"));
    mock.status = { ...idle, recording: true, warning: "The recording is expected to exceed 4 GiB (about 5.2 GiB at the limit of 3600 seconds). Review --max-duration" };
    await poll();
    const assertRecordingVisible = () => {
      const stop = visibleBox(find(".record-button"), area, "Stop recording button");
      const timer = visibleBox(find(".recording"), area, "Elapsed time");
      assert(!overlap(stop, timer), "Stop button covers the elapsed time");
    };
    content.scrollTop = 0;
    assertRecordingVisible();
    content.scrollTop = content.scrollHeight;
    assert(content.scrollTop > 0, "Recording content did not scroll");
    assertRecordingVisible();
  }));

for (const language of ["en", "ja"]) {
  await test(`target and recording controls fit the default window in ${language}`, () => atAppSize(640, 336, async (app) => {
    assert(document.documentElement.lang === language, "Recorder language was not applied");
    const area = belowCaption(app);
    const button = find(".record-button");
    const initial = visibleBox(button, area, "Start recording button");
    const assertActionPosition = () => {
      const box = visibleBox(button, area, "Recording button");
      assert(Math.abs(box.left - initial.left) < 1 && Math.abs(box.top - initial.top) < 1,
        "Recording button moved when the target or recording state changed");
    };
    const modes = [...document.querySelectorAll(".segment-face")];
    assert(modes.length === 3, "Capture mode controls missing");
    for (const mode of modes) {
      visibleBox(mode, area, "Capture mode label");
      visibleBox(mode.querySelector("svg"), area, "Capture mode icon");
    }
    mock.handlers.set("select_region", () => firstRegion);
    for (const mode of ["monitor", "window", "region"]) {
      await click(modeRadio(mode));
      if (mode === "region") await click(regionButton());
      assertActionPosition();
      await click(button);
      assertActionPosition();
      const content = visibleBox(find(".content"), area, "Recorder content");
      visibleBox(find(mode === "window" ? "#window" : "#monitor"), content, "Target picker");
      const summary = visibleBox(find(".summary"), area, "Saved settings summary");
      const timer = visibleBox(find(".recording"), area, "Elapsed time");
      const action = button.getBoundingClientRect();
      assert(!overlap(summary, action) && !overlap(timer, action) && !overlap(summary, timer),
        "Settings, timer and recording button must stay clear of one another");
      await click(button);
    }
  }), { setup: () => { mock.settings.language = language; } });
}

const typeFolder = async (value) => {
  const input = find("#save-dir");
  input.focus();
  input.value = value;
  input.dispatchEvent(new Event("input", { bubbles: true }));
  await settle();
  return input;
};
for (const reloadFails of [false, true]) {
  await test("refused FPS change preserves other drafts when reload " + (reloadFails ? "fails" : "succeeds"), async () => {
    await click(gear());
    await typeFolder("D:\\New");
    await editBitrate("30000");
    mock.handlers.set("update_settings", () => Promise.reject("Save failed"));
    if (reloadFails) mock.handlers.set("get_settings", () => Promise.reject("Reload failed"));
    await changeSelect("#fps", "30");
    assert(find("#fps").value === "60", "The refused FPS stayed selected");
    assert(find("#save-dir").value === "D:\\New" && bitrate().value === "30000", "Unrelated drafts were lost");
    const sent = updates()[0].settings;
    assert(sent.save_dir === mock.settings.save_dir && sent.video_bitrate_kbps === 12000, "Draft sent with FPS");
  }, { setup: () => { mock.settings.video_bitrate_kbps = 12000; } });
}

const folderError = "The save folder must be an absolute path";
const refuseFolder = () => mock.handlers.set("update_settings", () => Promise.reject(folderError));

for (const via of ["Enter", "Apply"]) {
  for (const reload of ["works", "fails"]) {
    await test(`a folder refused through ${via} keeps the typed text and takes the focus when the reload ${reload}`, async () => {
      await click(gear());
      refuseFolder();
      if (reload === "fails") mock.handlers.set("get_settings", () => Promise.reject("read failed"));
      const input = await typeFolder("Takes\\Today");
      if (via === "Enter") input.form.requestSubmit();
      else await click(input.form.querySelector("button"));
      await settle();
      assert(settingsAlerts()[0]?.startsWith(folderError), "Refusal missing");
      assert(input.value === "Takes\\Today", `Typed folder replaced by ${input.value}`);
      assert(document.activeElement === input, "The folder field did not take the focus");
      mock.handlers.clear();
      await changeSelect("#fps", "30");
      assert(mock.settings.save_dir === "C:\\Videos", "A refused folder was saved with another setting");
    });
  }
}

await test("one pair of quotes around the folder is removed before it is applied", async () => {
  await click(gear());
  for (const [typed, folder] of [['"D:\\My Clips"', "D:\\My Clips"], ['""D:\\x""', '"D:\\x"'], ['D:\\a"b', 'D:\\a"b']]) {
    const input = await typeFolder(typed);
    input.form.requestSubmit();
    await settle();
    assert(saveDirApplied().at(-1) === folder && input.value === folder, `${typed} was applied as ${saveDirApplied().at(-1)}`);
  }
});

for (const [language, mark] of [["en", "(not applied)"], ["ja", "（未適用）"]]) {
  await test(`unsaved text in the folder and bitrate fields is marked in ${language}`, async () => {
    await click(gear(language));
    const marked = (selector) => find(selector).labels[0].textContent.includes(mark);
    const fields = ["#save-dir", "#video-bitrate"];
    assert(!fields.some(marked), "Saved values are marked");
    await typeFolder("D:\\New");
    await editBitrate("30000");
    assert(fields.every(marked), "Edited fields are not marked");
    await click(gear(language));
    await click(gear(language));
    assert(find("#save-dir").value === "D:\\New" && fields.every(marked), "Reopening lost a draft or its mark");
    await submitBitrate();
    assert(!marked("#video-bitrate") && marked("#save-dir"), "Wrong marks after the bitrate was applied");
    find("#save-dir").form.requestSubmit();
    await settle();
    assert(!fields.some(marked), "An applied folder is still marked");
    await typeFolder("D:\\Newer");
    await typeFolder("D:\\New");
    assert(!marked("#save-dir"), "The saved text is marked after it was typed again");
  }, { setup: () => { mock.settings.language = language; mock.settings.video_bitrate_kbps = 12000; } });

  for (const [width, height] of [[640, 336], [320, 200]]) {
    await test(`settings errors stay visible while the page scrolls at ${width} × ${height} in ${language}`, () =>
      atAppSize(width, height, async (app) => {
        await click(gear(language));
        const shown = () => settingsAlerts().length;
        assert(shown() === 1, "Hotkey error missing");
        refuseFolder();
        const input = await typeFolder("Takes");
        input.form.requestSubmit();
        await settle();
        assert(shown() === 2, "Folder error missing");
        const content = find(".content");
        visibleBox(input, content.getBoundingClientRect(), "Focused folder field");
        const errors = find(".settings-errors");
        for (const top of [0, content.scrollHeight]) {
          content.scrollTop = top;
          for (const alert of document.querySelectorAll('[role="alert"]')) {
            alert.scrollIntoView({ block: "nearest" });
            visibleBox(alert, belowCaption(app), "Settings error");
          }
          assert(!overlap(errors.getBoundingClientRect(), visibleBox(content, belowCaption(app), "Settings")),
            "The errors cover the settings");
        }
        assert(content.scrollWidth <= content.clientWidth && errors.scrollWidth <= errors.clientWidth, "Settings scroll sideways");
      }), { setup: () => { mock.settings.language = language; failedHotkey.setup(); } });
  }
}

for (const [language, reason] of [["en", "Settings cannot be changed while recording."], ["ja", "録画中は設定を変更できません。"]]) {
  await test(`settings say why they are locked during a recording in ${language}`, async () => {
    await click(gear(language));
    assert(!find(".settings-page").textContent.includes(reason), "Idle settings claim a recording");
    mock.status = { ...idle, recording: true };
    await poll();
    assert(find("fieldset.settings").disabled && find(".settings-page").textContent.includes(reason), "Reason missing");
  }, { setup: () => { mock.settings.language = language; } });
}

const showingWindows = (...titles) => mock.handlers.set("list_windows", () => titles.map(([hwnd, title]) => ({ hwnd, title })));
const windowTitles = () => [...find("#window").options].map((option) => option.textContent.trim());
const focusWindow = async () => { window.dispatchEvent(new Event("focus")); await settle(); };
const windowRequests = () => argsOf("list_windows").length;

for (const viaStop of [false, true]) {
  await test(`a window that closed during its recording is deselected after ${viaStop ? "Stop" : "a poll reports the end"}`, async () => {
    const button = find(".record-button");
    await click(modeRadio("window"));
    await click(button);
    showingWindows([43, "Other"]);
    const before = windowRequests();
    // The window returns to the front before the page learns that the recording ended.
    await focusWindow();
    assert(windowRequests() === before && find("#window").value === "42", "The list changed during the recording");
    if (viaStop) {
      await click(button);
    } else {
      completeMockRecording({ saved_path: savedFile });
      await poll();
    }
    await settle();
    assert(find(".saved") && button.disabled, "The closed window can still be recorded");
    assert(windowRequests() === before + 1, `Expected one reload, got ${windowRequests() - before}`);
    await poll();
    assert(windowRequests() === before + 1, "A later poll reloaded the list again");
  });
}

await test("a window that closed during a recording between two polls is deselected", async () => {
  await click(modeRadio("window"));
  showingWindows([43, "Other"]);
  startMockRecording();
  completeMockRecording({ saved_path: savedFile });
  await poll();
  await settle();
  assert(find(".saved") && find(".record-button").disabled, "The closed window can still be recorded");
});

await test("the end of a recording refreshes windows once the open list closes", async () => {
  await click(modeRadio("window"));
  const list = find("#window");
  const before = windowRequests();
  const matches = list.matches.bind(list);
  list.matches = (selector) => selector === ":open" || matches(selector);
  showingWindows([43, "Other"]);
  startMockRecording();
  completeMockRecording({ saved_path: savedFile });
  await poll();
  assert(windowRequests() === before && list.value === "42", "The open list changed");
  delete list.matches;
  await poll();
  await settle();
  assert(windowRequests() === before + 1 && find(".record-button").disabled, "The closed window stayed selected");
  await poll();
  assert(windowRequests() === before + 1, "The deferred reload repeated");
});

await test("a focus reload inherits the pending post-recording refresh", async () => {
  await click(modeRadio("window"));
  const list = find("#window");
  const first = deferred();
  const next = deferred();
  mock.handlers.set("list_windows", () => first.promise);
  startMockRecording();
  completeMockRecording({ saved_path: savedFile });
  await poll();
  mock.handlers.set("list_windows", () => next.promise);
  await focusWindow();
  const matches = list.matches.bind(list);
  list.matches = (selector) => selector === ":open" || matches(selector);
  next.resolve([]);
  first.resolve([]);
  await settle();
  assert(list.value === "42", "An open list was updated");
  delete list.matches;
  showingWindows([43, "Other"]);
  await poll();
  assert(find(".record-button").disabled, "The new request dropped the refresh");
});

await test("switching to Window and focusing the app reload the window list without locking it", async () => {
  showingWindows([42, "Window"], [43, "Opened later"]);
  await click(modeRadio("window"));
  assert(same(windowTitles(), ["Window", "Opened later"]), `Stale list after the switch: ${windowTitles()}`);
  await changeSelect("#window", "43");
  const reload = deferred();
  mock.handlers.set("list_windows", () => reload.promise);
  await focusWindow();
  assert(!find("fieldset.target").disabled && !find(".record-button").disabled, "The reload locked the controls");
  reload.resolve([{ hwnd: 44, title: "New" }, { hwnd: 43, title: "Renamed" }]);
  await settle();
  assert(same(windowTitles(), ["New", "Renamed"]) && hotkeyTarget().hwnd === 43, "Stale list or lost selection after the focus");
  assert(document.activeElement === find("#window"), "The reload moved the focus");
  showingWindows([44, "New"]);
  await focusWindow();
  assert(hotkeyTarget() === null && find(".record-button").disabled, "Another window was selected silently");
});

await test("a failed automatic reload of the windows stays silent and the button reports it", async () => {
  await click(modeRadio("window"));
  mock.handlers.set("list_windows", () => Promise.reject("Could not get the window list: denied"));
  await focusWindow();
  assert(!find('[role="alert"]') && same(windowTitles(), ["Window"]), "The automatic reload showed its error or lost the list");
  await click(find(".refresh"));
  assert(find('[role="alert"]')?.textContent === "Could not get the window list: denied", "The button hid its error");
});

for (const windowOnly of [true, false]) {
  await test(`recovering on focus clears only the window error (window-only: ${windowOnly})`, async () => {
    if (!windowOnly) await click(modeRadio("window"));
    mock.handlers.set("list_monitors", failMonitorList);
    mock.handlers.set("list_windows", failWindowList);
    await click(find(".refresh"));
    assert(same(alerts(), [windowListError]), "Missing window error");
    await focusWindow();
    assert(same(alerts(), [windowListError]), "An unsuccessful reload changed the error");
    showingWindows([42, "Renamed"]);
    await focusWindow();
    assert(same(windowTitles(), ["Renamed"]), "The window did not recover");
    assert(same(alerts(), windowOnly ? [monitorListError] : []), `Wrong alerts after recovery: ${alerts()}`);
  }, windowOnly ? { setup: windowOnlySession } : {});
}

await test("focusing the app in Monitor mode requests no windows", async () => {
  const before = windowRequests();
  await focusWindow();
  assert(windowRequests() === before, "Windows were requested");
});

for (const [state, enter] of [
  ["recording", async () => click(find(".record-button"))],
  ["a refresh", async () => { mock.handlers.set("list_windows", () => new Promise(() => {})); await click(find(".refresh")); }],
  ["the countdown", async () => { mock.settings.start_countdown = true; await click(find(".record-button")); }],
  ["an open list", async () => {
    // Opening a picker needs a real click, so report the state that the page asks for.
    const matches = find("#window").matches.bind(find("#window"));
    find("#window").matches = (selector) => selector === ":open" || matches(selector);
  }],
]) {
  await test(`focusing the app during ${state} leaves the window list alone`, async () => {
    await click(modeRadio("window"));
    const late = deferred();
    mock.handlers.set("list_windows", () => late.promise);
    await focusWindow();
    mock.handlers.delete("list_windows");
    await enter();
    const before = windowRequests();
    await focusWindow();
    assert(windowRequests() === before, "The windows were requested");
    late.resolve([{ hwnd: 43, title: "Late" }]);
    await settle();
    assert(same(windowTitles(), ["Window"]), "A late answer replaced the list");
  }, state === "the countdown" ? withCountdown : {});
}

for (const [language, primary] of [["en", "2 (primary): DELL U2720Q (3840 × 2160)"], ["ja", "2（メイン）: DELL U2720Q (3840 × 2160)"]]) {
  await test(`equal monitors differ by number and the primary one is preselected in ${language}`, async () => {
    const labels = [...monitorPicker().options].map((option) => option.textContent.trim());
    assert(same(labels, ["1: DELL U2720Q (3840 × 2160)", primary]), `Wrong monitor names: ${labels}`);
    assert(same(hotkeyTarget(), { kind: "monitor", monitor_index: 2 }), "The primary monitor is not preselected");
    await chooseMonitor(0);
    await click(find(".refresh"));
    assert(same(hotkeyTarget(), { kind: "monitor", monitor_index: 1 }), "A refresh replaced the chosen monitor");
  }, { setup: () => {
    mock.settings.language = language;
    mock.handlers.set("list_monitors", () => [1, 2].map((index) =>
      ({ index, name: "DELL U2720Q", width: 3840, height: 2160, primary: index === 2 })));
  } });
}

for (const [language, primary] of [["en", "1 (primary) (1920 × 1080)"], ["ja", "1（メイン） (1920 × 1080)"]]) {
  await test(`a monitor without a name shows its number and size in ${language}`, () => {
    const labels = [...monitorPicker().options].map((option) => option.textContent.trim());
    assert(same(labels, [primary, "2 (1920 × 1080)"]), `Wrong monitor names: ${labels}`);
  }, { setup: () => {
    mock.settings.language = language;
    mock.handlers.set("list_monitors", () => [1, 2].map((index) =>
      ({ index, name: "", width: 1920, height: 1080, primary: index === 1 })));
  } });
}

const hotkeyHint = () => find(".hotkey-hint")?.textContent.trim();
const startChannel = () => argsOf("set_hotkey_target").at(-1).onStart;
const confirmedStarts = () => argsOf("confirm_hotkey_start").filter(({ accepted }) => accepted);

await test("a transient registration status failure restores the hint without user input", async () => {
  assert(hotkeyHint() === "Ctrl+Shift+F9 to start", "A lost startup reply left the hotkey hidden");
  assert(argsOf("end_hotkey_capture").length === 2, "Registration recovery did not stop after one retry");
}, { setup: () => {
  mock.handlers.set("end_hotkey_capture", () => {
    mock.handlers.delete("end_hotkey_capture");
    return Promise.reject("Missing status");
  });
} });

await test("a missing registration reply cannot block a native press and refresh recovers its hint", async () => {
  assert(!hotkeyHint(), "Unknown registration was advertised");
  assert(argsOf("end_hotkey_capture").length === 2, "Persistent failure kept retrying");
  await startChannel().onmessage(11);
  assert(confirmedStarts()[0]?.request === 11, "Lost status blocked the registered shortcut");
  mock.handlers.delete("end_hotkey_capture");
  await click(refreshMonitors());
  assert(hotkeyHint() === "Ctrl+Shift+F9 to start", "Refresh did not recover the registration");
  await click(gear());
  assert(!settingsAlerts().length, "Stale registration failure after recovery");
}, { setup: () => {
  mock.hotkeyRegistered = true;
  mock.handlers.set("end_hotkey_capture", () => Promise.reject("Missing status"));
} });

for (const outcome of ["success", "failure"]) {
  const retry = deferred();
  await test(`turning off the hotkey takes priority over a late registration ${outcome}`, async () => {
    await click(gear());
    const checkbox = settingsCheckbox("Enable hotkey");
    const save = deferred();
    mock.handlers.set("update_settings", () => save.promise);
    await click(checkbox);
    assert(!checkbox.checked && !argsOf("update_settings").length, "Save did not wait for the retry");
    await startChannel().onmessage(15);
    assert(!confirmedStarts().length, "Unknown registration overrode Off");
    if (outcome === "success") retry.resolve(hotkeyStatus());
    else retry.reject({ message: "Retry failed", status: hotkeyStatus() });
    await settle();
    assert(!checkbox.checked && argsOf("update_settings")[0]?.settings.hotkey_enabled === false,
      "A stale reply reversed the switch");
    await startChannel().onmessage(16);
    assert(!confirmedStarts().length, "A stale reply allowed a start during save");
    mock.settings.hotkey_enabled = false;
    mock.hotkeyRegistered = false;
    save.resolve(hotkeyStatus());
    await settle();
    assert(!checkbox.checked && !settingsAlerts().length, "The switch did not settle on Off");
  }, { setup: () => {
    mock.hotkeyRegistered = true;
    mock.handlers.set("end_hotkey_capture", () => {
      mock.handlers.set("end_hotkey_capture", () => retry.promise);
      return Promise.reject("Missing status");
    });
  } });
}

await test("a registered hotkey works even when the initial settings read fails", async () => {
  assert(alerts().includes("read failed"), "The settings error disappeared");
  assert(hotkeyHint() === "F13 to start", "The registered shortcut is missing");
  await startChannel().onmessage(12);
  assert(confirmedStarts()[0]?.request === 12, "The settings error blocked a registered key");
}, { setup: () => {
  mock.settings.hotkey = "F13";
  mock.handlers.set("get_settings", () => Promise.reject("read failed"));
} });

await test("minimizing during a hotkey start does not require another animation frame", async () => {
  const focused = document.hasFocus;
  const frame = window.requestAnimationFrame;
  try {
    document.hasFocus = () => true;
    window.requestAnimationFrame = () => 0;
    startChannel().onmessage(13);
    assert(!argsOf("confirm_hotkey_start").length, "Skipped the foreground input check");
    Object.defineProperty(document, "hidden", { configurable: true, value: true });
    document.dispatchEvent(new Event("visibilitychange"));
    await settle();
    assert(confirmedStarts()[0]?.request === 13, "A hidden window got stuck waiting for a frame");
    delete document.hidden;
    const pending = startChannel().onmessage(14);
    modeRadio("window").dispatchEvent(new PointerEvent("pointerdown", { bubbles: true }));
    Object.defineProperty(document, "hidden", { configurable: true, value: true });
    document.dispatchEvent(new Event("visibilitychange"));
    await pending;
    assert(confirmedStarts().length === 1, "Minimizing overtook a target click");
    assert(argsOf("confirm_hotkey_start").at(-1)?.accepted === false, "The canceled press would time out");
  } finally {
    window.requestAnimationFrame = frame;
    document.hasFocus = focused;
    delete document.hidden;
  }
});

await test("refresh can recover without waiting for a lost target reply", async () => {
  const { writes } = holdHotkeyTargetWrites();
  await click(modeRadio("window"));
  await click(find(".refresh"));
  assert(writes.length === 2, "Refresh waited for the lost reply");
  writes[1].resolve();
  await settle();
  assert(hotkeyHint() === "Ctrl+Shift+F9 to start", "The retry did not restore the shortcut");
  writes[0].reject("Late failure");
  await settle();
  assert(!alerts().length && writes.length === 2, "Late failure replaced a successful retry");
});

await test("a timed-out target write cannot overwrite the refreshed channel", async () => {
  const { writes, applied } = holdHotkeyTargetWrites();
  const original = window.setTimeout;
  let expire;
  try {
    window.setTimeout = (fn, delay, ...args) => {
      if (delay !== 2000) return original(fn, delay, ...args);
      expire = fn;
      return 0;
    };
    await click(modeRadio("window"));
  } finally {
    window.setTimeout = original;
  }
  expire();
  await settle();
  assert(alerts()[0]?.includes("timed out") && !find(".record-button").disabled, "Missing timeout or button");
  await click(modeRadio("monitor"));
  writes[1].resolve();
  await settle();
  writes[0].resolve();
  await settle();
  assert(!alerts().length && applied().kind === "monitor" && hotkeyHint()?.includes("to start"),
    "The late write displaced the current monitor");
});

await test("an old confirmation error cannot disable the refreshed channel", async () => {
  const reply = deferred();
  mock.handlers.set("confirm_hotkey_start", () => reply.promise);
  const pending = startChannel().onmessage(1);
  await frame();
  assert(argsOf("confirm_hotkey_start").length === 1, "The first confirmation never started");
  mock.handlers.delete("confirm_hotkey_start");
  await click(refreshMonitors());
  reply.reject("Old error");
  await pending;
  await startChannel().onmessage(2);
  assert(!alerts().length && confirmedStarts().at(-1)?.request === 2,
    "The old confirmation disabled the replacement channel");
});

for (const mode of ["monitor", "window", "region"]) {
  await test(`a same-target ${mode} refresh keeps the hotkey press in progress`, async () => {
    if (mode !== "monitor") await click(modeRadio(mode));
    if (mode === "region") {
      mock.handlers.set("select_region", () => firstRegion);
      await click(regionButton());
    }
    const focused = document.hasFocus;
    const frame = window.requestAnimationFrame;
    const frames = [];
    try {
      document.hasFocus = () => true;
      window.requestAnimationFrame = (fn) => frames.push(fn);
      const pending = startChannel().onmessage(14);
      await click(find(".refresh"));
      while (frames.length) frames.shift()(performance.now());
      await pending;
      assert(confirmedStarts()[0]?.request === 14, "Refresh lost a pending start");
    } finally {
      window.requestAnimationFrame = frame;
      document.hasFocus = focused;
    }
  });
}

await test("a queued target click cancels a start, and a hidden window can still confirm", async () => {
  const focused = document.hasFocus;
  try {
    document.hasFocus = () => true;
    const pending = startChannel().onmessage(1);
    await click(modeRadio("window"));
    await pending;
    assert(!confirmedStarts().length, "Start overtook the queued click");
    Object.defineProperty(document, "hidden", { configurable: true, value: true });
    startChannel().onmessage(2);
    assert(confirmedStarts()[0]?.request === 2, "A hidden window waited for a frame");
  } finally {
    document.hasFocus = focused;
    delete document.hidden;
  }
});

await test("refresh replaces a broken start channel even with only one monitor", async () => {
  const previous = startChannel();
  mock.handlers.set("confirm_hotkey_start", () => Promise.reject("Connection failed"));
  await previous.onmessage(1);
  await settle();
  assert(alerts()[0]?.includes("Connection failed"), "A failed confirmation was not reported");
  mock.handlers.delete("confirm_hotkey_start");
  await click(refreshMonitors());
  assert(!alerts().length && startChannel() !== previous, "Refresh did not replace the broken channel");
  await startChannel().onmessage(2);
  assert(confirmedStarts().at(-1)?.request === 2, "The new channel cannot confirm");
});

await test("only the settled selection can confirm a hotkey start, even after switching back", async () => {
  const monitor = startChannel();
  const { writes } = holdHotkeyTargetWrites();
  await click(modeRadio("window"));
  const win = startChannel();
  assert(!hotkeyHint(), "The previous monitor was still advertised");
  monitor.onmessage(1);
  win.onmessage(2);
  await click(modeRadio("monitor"));
  const newer = startChannel();
  writes[0].resolve();
  await settle();
  newer.onmessage(3);
  writes[1].resolve();
  await settle();
  const retry = startChannel();
  retry.onmessage(4);
  assert(!hotkeyHint() && !confirmedStarts().length, "An unsettled write authorized a start");
  writes[2].resolve();
  await settle();
  monitor.onmessage(5);
  win.onmessage(6);
  await newer.onmessage(7);
  await retry.onmessage(8);
  assert(same(confirmedStarts().map((args) => args.request), [8]), "A stale channel authorized a start");
});

for (const late of [false, true]) {
  await test(`a hotkey target error ${late ? "after" : "before"} a recording failure preserves both messages`, async () => {
    const { writes } = holdHotkeyTargetWrites();
    await click(modeRadio("window"));
    const failure = "Could not start recording: insufficient space";
    const targetError = "Target update rejected";
    if (!late) {
      writes[0].reject(targetError);
      await settle();
    }
    failMockStart(failure);
    await poll();
    if (late) {
      writes[0].reject(targetError);
      await settle();
    }
    assert(alerts().length === 2 && alerts()[0] === failure && alerts()[1].includes(targetError),
      `One failure hid the other: ${alerts()}`);
    await click(modeRadio("region"));
    assert(writes[1].target === null, "The empty selection was not sent");
    writes[1].resolve();
    await settle();
    assert(same(alerts(), [failure]) && !hotkeyHint(), "Clearing the target removed the wrong message");
  });
}

await test("a failed target change matters only once the hotkey is registered", async () => {
  const { writes } = holdHotkeyTargetWrites();
  await click(modeRadio("window"));
  const error = "Target update rejected";
  writes[0].reject(error);
  await settle();
  assert(!alerts().length && !hotkeyHint(), "An unregistered hotkey showed a warning");
  await click(gear());
  await click(resetHotkeyButton());
  await click(gear());
  assert(alerts()[0]?.includes(error) && hotkeyHint() === "Hotkey target not updated", "Registration lost the warning");
}, failedHotkey);

await test("an unselected region hides the start hint and keeps the Stop hint for a CLI recording", async () => {
  const button = find(".record-button");
  assert(hotkeyHint() === "Ctrl+Shift+F9 to start", "The selected monitor has no start hint");
  await click(modeRadio("region"));
  assert(button.disabled && !hotkeyHint(), "An unselected region advertised Start");
  mock.status = { ...startMockRecording(), from_cli: true };
  await poll();
  assert(!button.disabled && hotkeyHint() === "Ctrl+Shift+F9 to stop", "An unselected region hid Stop");
  await click(button);
  assert(find(".saved")?.textContent.includes(savedFile) && button.disabled && !hotkeyHint(),
    "Stopping did not return to the unselected state");
  mock.handlers.set("select_region", () => firstRegion);
  await click(regionButton());
  assert(!button.disabled && hotkeyHint() === "Ctrl+Shift+F9 to start", "Selecting a region did not restore the start hint");
});

for (const [language, starts, stops, warning, advice] of [
  ["en", "to start", "to stop", "Hotkey target not updated", "Refresh the list to retry, or use the record button."],
  ["ja", "で開始", "で停止", "ホットキーの対象が未更新です", "一覧を更新して再試行するか、録画ボタンを使ってください。"],
]) {
  await test(`a failed target update replaces only the hotkey start hint in ${language}`, async () => {
    const previous = startChannel();
    const { writes, applied } = holdHotkeyTargetWrites();
    await click(modeRadio("window"));
    assert(writes.length === 1 && !hotkeyHint(), "A pending write advertised Start");
    const error = "Target update rejected";
    const diagnostic = `${advice} ${error}`;
    writes[0].reject(error);
    await settle();
    assert(same(alerts(), [diagnostic]) && hotkeyHint() === warning, "The target failure was not reported");
    assert(applied()?.kind === "monitor", "The fixture did not keep the previous target");

    previous.onmessage(1);
    startChannel().onmessage(2);
    assert(!confirmedStarts().length, "A failed update authorized a start");
    const button = find(".record-button");
    await click(button);
    assert(argsOf("start_recording")[0].target.kind === "window" && !alerts().length && hotkeyHint() === `Ctrl+Shift+F9 ${stops}`,
      "Start did not use the displayed target or show the Stop hint");
    await click(button);
    assert(same(alerts(), [diagnostic]) && hotkeyHint() === warning, "Stopping cleared the failed target warning");

    await click(find(".refresh"));
    assert(writes.length === 2 && writes[1].target.hwnd === 42 && hotkeyHint() === warning,
      "Refresh did not retry the same window or cleared the warning too soon");
    writes[1].resolve();
    await settle();
    previous.onmessage(3);
    await startChannel().onmessage(4);
    assert(same(confirmedStarts().map((args) => args.request), [4]), "Retry did not enable just the selected window");
    assert(!alerts().length && hotkeyHint() === `Ctrl+Shift+F9 ${starts}`, "The start hint did not return after a successful update");
  }, { setup: () => { mock.settings.language = language; } });
}

const checkActionBarFits = (app) => {
  const area = belowCaption(app);
  const parts = [".recording", ".hotkey-hint", ".summary", ".record-button"].map(find).filter(Boolean);
  const boxes = parts.map((part) => visibleBox(part, area, part.className));
  for (const [index, box] of boxes.entries()) {
    assert(!boxes.slice(index + 1).some((other) => overlap(box, other)), `${parts[index].className} overlaps`);
  }
  assert(parts.every((part) => part.scrollWidth <= part.clientWidth), "Text is cut off");
  assert(find(".content").clientHeight >= 44, `Only ${find(".content").clientHeight}px left for the target`);
};

for (const language of ["en", "ja"]) {
  for (const height of [200, 241]) {
    await test(`target warnings and long shortcuts fit at 320 × ${height} in ${language}`, () =>
      atAppSize(320, height, async (app) => {
        const picker = monitorPicker();
        picker.focus();
        await frame();
        const content = find(".content");
        visibleBox(picker, content.getBoundingClientRect(), "Monitor before the failure");
        const button = find(".record-button");
        const top = button.getBoundingClientRect().top;
        mock.handlers.set("set_hotkey_target", () => Promise.reject("Target update rejected"));
        await chooseMonitor(1);
        await frame();
        assert(alerts().length === 1 && hotkeyHint() && document.activeElement === picker, "Missing warning or focus");
        visibleBox(picker, content.getBoundingClientRect(), "Monitor after the failure");
        checkActionBarFits(app);
        mock.status = { ...startMockRecording(), from_cli: true, elapsed_ms: 36_061_000, settings: {
          codec: "h264", fps: 60, video_bitrate_kbps: 200000, with_audio: true, audio_bitrate_kbps: 320,
          with_cursor: false, with_input_log: true,
        } };
        await poll();
        assert(!alerts().length && hotkeyHint()?.includes("MediaTrackPrevious"), "Warning hid the Stop shortcut");
        assert(button.getBoundingClientRect().top === top, "The record button moved");
        checkActionBarFits(app);
      }), { setup: () => {
        twoMonitors();
        Object.assign(mock.settings, {
          language, hotkey: "Ctrl+Alt+Shift+Super+MediaTrackPrevious",
          video_bitrate_kbps: 200000, fps: 60, with_audio: false, with_cursor: false, with_input_log: true,
        });
      } });
  }
}

for (const [language, starts, stops] of [["en", "to start", "to stop"], ["ja", "で開始", "で停止"]]) {
  for (const [width, height] of [[640, 336], [320, 200]]) {
    await test(`the action bar names the hotkey at ${width} × ${height} in ${language}`, () => atAppSize(width, height, async (app) => {
      assert(hotkeyHint() === `Ctrl+Alt+Shift+Win+R ${starts}`, `Wrong idle hint: ${hotkeyHint()}`);
      checkActionBarFits(app);
      mock.status = { ...idle, recording: true, elapsed_ms: 9_000_000, settings: {
        codec: "h264", video_bitrate_kbps: 15000, audio_bitrate_kbps: 192, fps: 60,
        with_audio: true, with_cursor: true, with_input_log: false,
      } };
      await poll();
      assert(hotkeyHint() === `Ctrl+Alt+Shift+Win+R ${stops}`, `Wrong hint while recording: ${hotkeyHint()}`);
      checkActionBarFits(app);
    }), { setup: () => { mock.settings.language = language; mock.settings.hotkey = "Ctrl+Alt+Shift+Super+KeyR"; } });
  }
}

await test("the action bar names no hotkey that is off", async () => {
  await startChannel().onmessage(12);
  assert(!confirmedStarts().length, "A disabled hotkey was authorized");
  assert(!hotkeyHint(), `Hotkey shown: ${hotkeyHint()}`);
}, { setup: () => { mock.settings.hotkey_enabled = false; } });

await test("the action bar names no hotkey that could not be registered", async () => {
  await startChannel().onmessage(12);
  assert(!confirmedStarts().length && argsOf("end_hotkey_capture").length === 1, "A real registration failure was retried or authorized");
  assert(!hotkeyHint(), `Hotkey shown: ${hotkeyHint()}`);
  await click(gear());
  await click([...document.querySelectorAll("button")].find((button) => button.textContent.trim() === "Reset to default"));
  await click(gear());
  assert(hotkeyHint() === "Ctrl+Shift+F9 to start", "The registered hotkey is missing");
}, failedHotkey);

await test("the hotkey is shown with the character of the keyboard layout", async () => {
  assert(hotkeyHint() === "Ctrl+Alt+; to start", `Wrong hint: ${hotkeyHint()}`);
  mock.hotkeyKeyLabel = "=";
  await click(gear());
  assert(find("#hotkey-value").textContent.trim() === "Ctrl+Alt+=", "Opening Settings kept the old layout");
  mock.hotkeyKeyLabel = "$";
  window.dispatchEvent(new Event("focus"));
  await settle();
  assert(find("#hotkey-value").textContent.trim() === "Ctrl+Alt+$", "Focusing the app kept the old layout");
  mock.hotkeyKeyLabel = null;
  await click(resetHotkeyButton());
  assert(find("#hotkey-value").textContent.trim() === "Ctrl+Shift+F9", "The label outlived its key");
  assert(argsOf("apply_hotkey").at(-1).hotkey === "Ctrl+Shift+F9", "The label reached the stored key");
}, { setup: () => {
  mock.settings.hotkey = "Ctrl+Alt+Equal";
  mock.hotkeyKeyLabel = ";";
} });

for (const command of ["begin_hotkey_capture", "apply_hotkey"]) {
  await test(`a failed ${command} keeps showing the registered shortcut`, async () => {
    await click(gear());
    mock.handlers.set(command, () => Promise.reject({ message: hotkeyFailure, status: hotkeyStatus() }));
    await click(command === "begin_hotkey_capture" ? find(".hotkey-capture") : resetHotkeyButton());
    assert(same(settingsAlerts(), [hotkeyFailure]), "Hotkey error missing");
    await click(gear());
    assert(hotkeyHint() === "Ctrl+Shift+F9 to start", "A rejected edit hid the working hotkey");
  });
}

function resetHotkeyButton() {
  return [...document.querySelectorAll("button")].find((button) => button.textContent.trim() === "Reset to default");
}

await test("a failed shortcut change keeps the shortcut field in view", () => atAppSize(320, 200, async () => {
  await click(gear());
  const field = find(".hotkey-capture");
  await click(field);
  field.scrollIntoView({ block: "end" });
  mock.handlers.set("apply_hotkey", () => Promise.reject({ message: hotkeyFailure, status: hotkeyStatus() }));
  await press("F13", { code: "F13", keyCode: 124 });
  assert(same(settingsAlerts(), [hotkeyFailure]), "Hotkey error missing");
  visibleBox(field, find(".content").getBoundingClientRect(), "Shortcut field");
}));

await test("a failed apply can report the newly saved and registered shortcut", async () => {
  await click(gear());
  const previous = mock.settings.hotkey;
  const message = "Could not unregister the hotkey: old key / Could not roll back the settings: save failed";
  mock.handlers.set("apply_hotkey", ({ hotkey }) => {
    mock.settings.hotkey = hotkey;
    mock.hotkeyRegistered = true;
    return Promise.reject({ message, status: hotkeyStatus() });
  });
  await click(resetHotkeyButton());
  assert(same(settingsAlerts(), [message]), "Rollback error missing");
  assert(mock.settings.hotkey !== previous, "The fixture did not save a new key");
  assert(find(".hotkey-capture").textContent.includes("Ctrl+Shift+F9"), "Settings retained the old key");
  await click(settingsCheckbox("Include cursor"));
  assert(argsOf("update_settings").at(-1).settings.hotkey === mock.settings.hotkey, "The next save sent the old key");
  await click(gear());
  assert(hotkeyHint() === "Ctrl+Shift+F9 to start", "The newly registered key was not shown");
}, { setup: () => { mock.settings.hotkey = "Ctrl+Alt+KeyR"; } });

await test("failed enabling leaves the shortcut off, and another saved key can be enabled", async () => {
  await click(gear());
  const message = "Could not save the settings: denied / Could not unregister the hotkey: old key / The system may keep this shortcut reserved until pxlspool restarts";
  const enabled = settingsCheckbox("Enable hotkey");
  mock.handlers.set("update_settings", () => Promise.reject({ message, status: hotkeyStatus() }));
  mock.handlers.set("get_settings", () => Promise.reject("Reload failed"));
  await click(enabled);
  assert(!enabled.checked && settingsAlerts().join(" ").includes(message), "Failed enable did not restore the off setting or show the error");
  await click(gear());
  assert(!hotkeyHint(), "Disabled shortcut was advertised");
  mock.handlers.delete("update_settings");
  await click(gear());
  await click(find(".hotkey-capture"));
  await press("F13", { code: "F13", keyCode: 124 });
  assert(mock.settings.hotkey === "F13" && !mock.settings.hotkey_enabled, "Changing a disabled key enabled it");
  await click(settingsCheckbox("Enable hotkey"));
  await click(gear());
  assert(hotkeyHint() === "F13 to start", "A different key did not become available");
}, { setup: () => { mock.settings.hotkey_enabled = false; } });

await test("a failed disable can leave an enabled shortcut unavailable across an unrelated save", async () => {
  await click(gear());
  mock.handlers.set("update_settings", () => {
    mock.hotkeyRegistered = false;
    return Promise.reject({ message: hotkeyFailure, status: hotkeyStatus() });
  });
  const enabled = settingsCheckbox("Enable hotkey");
  await click(enabled);
  assert(enabled.checked && same(settingsAlerts(), [hotkeyFailure]), "Failed disable did not restore the saved setting");
  mock.handlers.delete("update_settings");
  await click(settingsCheckbox("Include cursor"));
  assert(same(settingsAlerts(), [hotkeyFailure]), "An unrelated save hid the failed registration");
  await click(gear());
  assert(!hotkeyHint(), "An unrelated save advertised an unregistered key");
});

await test("a failed disable can restore a shortcut that was unavailable at launch", async () => {
  await click(gear());
  assert(same(settingsAlerts(), [hotkeyFailure]), "Launch error missing");
  mock.handlers.set("update_settings", () => {
    mock.hotkeyRegistered = true;
    return Promise.reject({ message: "Save failed", status: hotkeyStatus() });
  });
  await click(settingsCheckbox("Enable hotkey"));
  assert(same(settingsAlerts(), ["Save failed"]), "Registration error survived a successful restoration");
  await click(gear());
  assert(hotkeyHint() === "Ctrl+Shift+F9 to start", "The recovered shortcut was not shown");
}, failedHotkey);

await test("disabling a shortcut while leaving capture saves the requested state", async () => {
  await click(gear());
  await click(find(".hotkey-capture"));
  const end = deferred();
  mock.handlers.set("end_hotkey_capture", () => end.promise);
  const enabled = settingsCheckbox("Enable hotkey");
  await click(enabled);
  assert(!enabled.checked && !argsOf("update_settings").length, "The save overtook restoration");
  mock.hotkeyRegistered = true;
  end.resolve(hotkeyStatus());
  await settle();
  assert(argsOf("update_settings").at(-1).settings.hotkey_enabled === false, "Restoration discarded the disable");
  assert(!enabled.checked && !mock.hotkeyRegistered, "The shortcut stayed enabled");
  await click(gear());
  assert(!hotkeyHint(), "The restored key stayed in the hint after disabling it");
});

await test("a failed restoration cannot report an error for a newer capture", async () => {
  await click(gear());
  const button = find(".hotkey-capture");
  await click(button);
  const end = deferred();
  mock.handlers.set("end_hotkey_capture", () => end.promise);
  await press("Escape", { code: "Escape" });
  await click(button);
  end.reject({ message: hotkeyFailure, status: hotkeyStatus() });
  await settle();
  assert(button.classList.contains("capturing") && !settingsAlerts().length,
    "An earlier restoration error replaced the new capture feedback");
  mock.handlers.delete("end_hotkey_capture");
  await click(gear());
  assert(hotkeyHint() === "Ctrl+Shift+F9 to start", "Canceling the new capture did not restore the key");
});

await test("an apply transport error leaves the shortcut unconfirmed", async () => {
  await click(gear());
  mock.handlers.set("apply_hotkey", () => Promise.reject("Connection lost"));
  await click(resetHotkeyButton());
  assert(same(settingsAlerts(), ["Connection lost"]), "Transport error missing");
  await click(gear());
  assert(!hotkeyHint(), "An unconfirmed shortcut was advertised");
});

for (const [key, modifiers] of [["F5", {}], ["r", { ctrlKey: true }], ["R", { ctrlKey: true, shiftKey: true }]]) {
  await test(`${modifiers.ctrlKey ? "Ctrl+" : ""}${key} refreshes the targets instead of the page`, async () => {
    await click(modeRadio("region"));
    mock.handlers.set("select_region", () => firstRegion);
    await click(regionButton());
    monitorPicker().focus();
    const refresh = deferred();
    mock.handlers.set("list_monitors", () => refresh.promise);
    const requests = () => argsOf("list_monitors").length;
    const before = requests();
    assert((await hold(key, modifiers)).defaultPrevented, "The page would reload");
    assert(requests() === before + 1, "The monitors were not refreshed");
    await frame();
    window.dispatchEvent(new KeyboardEvent("keydown", { key, ...modifiers }));
    refresh.resolve(monitorSizes([1, 1920, 1080])().map((monitor) => ({ ...monitor, name: "Monitor" })));
    await settle();
    assert(requests() === before + 1, "A key press during the refresh started another one");
    assert(same(hotkeyTarget(), { kind: "region", ...firstRegion }), "The region was lost");
    assert(document.activeElement === monitorPicker(), "The refresh lost the focus");

    await click(find(".record-button"));
    assert((await hold(key, modifiers)).defaultPrevented && requests() === before + 1, "Refreshed or reloaded while recording");
    await click(gear());
    assert((await hold(key, modifiers)).defaultPrevented && requests() === before + 1, "Refreshed or reloaded in the settings");
  });
}

const contextMenu = (target) => {
  const event = new MouseEvent("contextmenu", { bubbles: true, cancelable: true });
  target.dispatchEvent(event);
  return !event.defaultPrevented;
};

await test("only text fields and selected text keep a context menu", async () => {
  assert(!contextMenu(find(".target-label")) && !contextMenu(modeRadio("monitor")), "The page menu can reload the page");
  await click(gear());
  assert(contextMenu(find("#save-dir")) && contextMenu(bitrate()), "Text field menu blocked");
  assert(!contextMenu(settingsCheckbox("Include cursor")), "The page menu can reload the page from a checkbox");
  assert(!(await hold("a", { ctrlKey: true })).defaultPrevented, "Select all was blocked");
  getSelection().selectAllChildren(find("#input-log-hint"));
  assert(contextMenu(find("#input-log-hint")), "Selected text cannot be copied from its menu");
  getSelection().removeAllRanges();
}, { setup: () => { mock.settings.video_bitrate_kbps = 12000; } });

await test("an external start moves focus from a locked setting to Back", async () => {
  await click(gear());
  find("#save-dir").focus();
  startMockRecording();
  await poll();
  await settle();
  assert(document.activeElement === find(".page-header button"), "Disabling settings lost keyboard focus");
});

await test("a CLI recording is not shown as a recording of the selected target", async () => {
  const label = () => find(".target-label").textContent.trim();
  await click(find(".record-button"));
  await poll();
  assert(label() === "Recording target", "The target of the own recording is in doubt");
  // Another recording can follow between two polls.
  mock.status = { ...idle, recording: true, from_cli: true, session_serial: mock.status.session_serial + 1 };
  await poll();
  assert(label() === "Target for the next recording", "The CLI recording was taken for the previous one");
  await click(find(".record-button"));
  // The hotkey records the selected target.
  startMockRecording();
  await poll();
  assert(label() === "Recording target", "The target of the hotkey recording is in doubt");
  mock.status = { ...idle };
  await poll();
  mock.status = { ...idle, recording: true, from_cli: true, settings: null };
  await poll();
  assert(label() === "Target for the next recording", `The CLI recording claims the selected target: ${label()}`);
  await atAppSize(320, 200, (app) => {
    assert(visibleBox(find(".target-label"), belowCaption(app), "Target label").height > 10, "The label is hidden in a small window");
  });
  mock.status = { ...idle };
  await poll();
  assert(label() === "Recording target", "The label survived the recording");
});

for (const [elapsed, shown] of [[3_599_000, "59:59"], [3_600_000, "1:00:00"], [9_000_000, "2:30:00"], [36_061_000, "10:01:01"]]) {
  await test(`an elapsed time of ${elapsed / 1000} seconds reads ${shown}`, async () => {
    mock.status = { ...idle, recording: true, elapsed_ms: elapsed };
    await poll();
    assert(find(".elapsed").textContent === shown, `Wrong elapsed time: ${find(".elapsed").textContent}`);
  });
}

await test("a long window title does not make the page scroll sideways", async () => {
  for (const [width, height] of [[640, 336], [320, 200]]) {
    await atAppSize(width, height, async () => {
      showingWindows([42, "A window with an exceptionally long title ".repeat(4)]);
      await click(modeRadio("window"));
      const content = find(".content");
      assert(windowTitles()[0].length > 100 && content.scrollWidth <= content.clientWidth,
        `Content is ${content.scrollWidth}px wide in ${content.clientWidth}px`);
      visibleBox(find("#window"), find(".inline").getBoundingClientRect(), "Window list");
      await click(modeRadio("monitor"));
    });
  }
});

const updateText = {
  en: {
    ready: ["pxlspool 0.5.0 is ready. It opens at the next start.", "Restart now"],
    available: ["pxlspool 0.5.0 is available.", "Open download page"],
  },
  ja: {
    ready: ["pxlspool 0.5.0 の準備ができました。次回の起動から使われます。", "今すぐ再起動"],
    available: ["pxlspool 0.5.0 を利用できます。", "ダウンロードページを開く"],
  },
};
const updateTrigger = () => find(".titlebar .update-trigger");
const updatePanel = () => find(".update-panel");
const updateButton = () => updatePanel()?.querySelector(".secondary");
async function clickUpdate() {
  if (updatePanel()?.hidden) await click(updateTrigger());
  await click(updateButton());
}
const updateAnnouncer = () => announcers()[1];
const autoUpdateCheckbox = () => find('.auto-update input[type="checkbox"]');
const withUpdate = (state, language = "en") => ({ setup: () => {
  mock.update = { state, version: "0.5.0" };
  mock.settings.language = language;
} });

await test("the update state is requested at the start and with each poll, and nothing is shown without one", async () => {
  const requests = () => argsOf("update_status").length;
  assert(requests() === 1, `Expected one request at the start, got ${requests()}`);
  await poll();
  assert(requests() === 2, `Expected one request per poll, got ${requests()}`);
  assert(!updatePanel() && updateAnnouncer().textContent === "", "An update is shown without one");
});

for (const language of ["en", "ja"]) {
  for (const state of ["ready", "available"]) {
    const [text, action] = updateText[language][state];
    await test(`the ${state} update names its version and action in ${language}`, async () => {
      assert(updateAnnouncer().textContent === text, "Wrong announcement");
      assert(updateTrigger() && updatePanel().hidden, "Expected a collapsed title bar notification");
      await click(updateTrigger());
      assert(!updatePanel().hidden && updatePanel().textContent.includes("0.5.0"), "Missing version");
      assert(updateButton().textContent.trim() === action && !updateButton().disabled, "Action missing or disabled");
      assert(updateButton().getAttribute("aria-describedby").split(" ").every(id => document.getElementById(id)?.textContent),
        "The action is not described by the update");
      const command = state === "ready" ? "restart_for_update" : "open_release_page";
      await clickUpdate();
      assert(argsOf(command).length === 1, `${command} was not requested once`);
    }, withUpdate(state, language));

    for (const [width, height] of [[640, 336], [320, 200]]) {
      await test(`the ${state} update, a saved path, a warning and errors are all reachable at ${width} × ${height} in ${language}`, () =>
        atAppSize(width, height, async (app) => {
          mock.status = { ...idle, error: "Capture failed", failure_serial: 1, warning: "Cannot record audio",
            saved_path: `C:\\Videos\\${"long folder name\\".repeat(6)}out.mp4` };
          await poll();
          for (const command of ["restart_for_update", "open_release_page"]) {
            mock.handlers.set(command, () => Promise.reject("Update failed"));
          }
          const bounds = app.getBoundingClientRect();
          const trigger = visibleBox(updateTrigger(), bounds, "Update trigger");
          assert(!overlap(trigger, find(".brand").getBoundingClientRect()), "Trigger overlaps brand");
          await click(updateTrigger());
          visibleBox(updatePanel(), bounds, "Update panel");
          visibleBox(updateButton(), updatePanel().getBoundingClientRect(), "Update action");
          await clickUpdate();
          assert(updatePanel().hidden, "Error covered by update panel");
          assert(same(alerts(), ["Capture failed", "Update failed"]), `Wrong errors: ${alerts()}`);
          const content = find(".content");
          for (const container of [app, content]) {
            assert(container.scrollWidth <= container.clientWidth, "The page scrolls sideways");
          }
          const parts = [
            find("fieldset.target"), find(".saved-row"), find(".warning"),
            ...document.querySelectorAll(".error"),
          ];
          for (const part of parts.slice(1)) {
            part.scrollIntoView({ block: "center" });
            visibleBox(part, content.getBoundingClientRect(), part.className || part.textContent.trim());
          }
          const boxes = parts.map((part) => part.getBoundingClientRect());
          for (const [index, box] of boxes.entries()) {
            assert(!boxes.slice(index + 1).some((other) => overlap(box, other)), `Overlap at ${parts[index].className}`);
          }
        }), withUpdate(state, language));
    }
  }
}

await test("each update version is announced once and never again by polls, recordings or a page change", async () => {
  const region = updateAnnouncer();
  let changes = 0;
  const observer = new MutationObserver((records) => { changes += records.length; });
  observer.observe(region, { childList: true, characterData: true, subtree: true });
  try {
    mock.update = { state: "ready", version: "0.5.0" };
    await poll();
    const first = changes;
    assert(first > 0 && region.textContent === updateText.en.ready[0], "The update was not announced");
    for (let i = 0; i < 3; i++) await poll();
    mock.status = { ...idle, recording: true };
    await poll();
    mock.status = { ...idle, saved_path: savedFile };
    await poll();
    await click(gear());
    await click(gear());
    assert(changes === first && updateAnnouncer() === region, "The update was announced again");
    assert(!announced().includes("0.5.0"), "The recording announcement repeats the update");
    mock.update = { state: "ready", version: "0.5.1" };
    await poll();
    const second = changes;
    assert(second > first && region.textContent.includes("0.5.1"), "The newer version was not announced");
    await poll();
    assert(changes === second, "The newer version was announced again");
    assert(!updatePanel().closest('[aria-live], [role="status"], [role="alert"]'), "The visible row is a second live region");
  } finally {
    observer.disconnect();
  }
});

await test("an update that appears leaves the focus and the row alone at later polls", async () => {
  const button = find(".record-button");
  button.focus();
  mock.update = { state: "ready", version: "0.5.0" };
  await poll();
  assert(updatePanel() && document.activeElement === button, "The appearing row moved the focus");
  await click(updateTrigger());
  const action = updateButton();
  action.focus();
  await poll();
  assert(updateButton() === action && document.activeElement === action, "A poll replaced the focused action");
  mock.update = { state: "ready", version: "0.5.1" };
  await poll();
  assert(updatePanel().textContent.includes("0.5.1"), "The row kept the older version");
  assert(updateButton() === action && document.activeElement === action, "A newer version replaced the focused action");
});

await test("the title bar notification dismisses without invoking the update", async () => {
  const trigger = updateTrigger();
  await click(trigger);
  assert(trigger.getAttribute("aria-expanded") === "true", "Not expanded");
  await click(find(".update-heading button"));
  assert(updatePanel().hidden && document.activeElement === trigger, "Close did not return focus");
  await click(trigger);
  updateButton().focus();
  await press("Escape");
  assert(updatePanel().hidden && document.activeElement === trigger, "Escape did not return focus");
  await click(trigger);
  find(".content").dispatchEvent(new PointerEvent("pointerdown", { bubbles: true }));
  await settle();
  assert(updatePanel().hidden && !argsOf("restart_for_update").length, "Outside press did not dismiss");
}, withUpdate("ready"));

await test("Escape cancels the countdown while the update notice is open", async () => {
  await click(find(".record-button"));
  await click(updateTrigger());
  assert(countdownTimer() && !updatePanel().hidden, "The notice is not open during a countdown");
  await press("Escape");
  assert(!countdownTimer() && find(".record-button").textContent.includes("Start in 3s"), "Escape left the countdown running");
  assert(updatePanel().hidden, "Escape left the notice open");
}, { setup: () => {
  mock.settings.start_countdown = true;
  mock.update = { state: "ready", version: "0.5.0" };
} });

await test("a double-click on a title bar toggle acts once", async () => {
  await doubleClick(updateTrigger());
  assert(!updatePanel().hidden, "The second click closed the update notice");
  await doubleClick(gear());
  assert(find(".settings-page"), "The second click closed Settings");
  await doubleClick(gear());
  assert(find(".main-view"), "The second click reopened Settings");
}, { setup: () => { mock.update = { state: "ready", version: "0.5.0" }; } });

await test("polling cannot turn a focused download into a restart", async () => {
  await click(updateTrigger());
  updateButton().focus();
  mock.update = { state: "ready", version: "0.5.0" };
  await poll();
  assert(updatePanel().hidden && document.activeElement === updateTrigger(), "Changed action kept focus");
  await click(updateTrigger());
  assert(updateButton().textContent.trim() === "Restart now", "Restart action not available");
}, withUpdate("available"));

await test("a restart is offered only while nothing runs", async () => {
  assert(!updateButton().disabled, "Restart unavailable while idle");
  mock.status = { ...idle, recording: true };
  await poll();
  assert(updateButton().disabled, "Restart available during a recording");
  mock.status = { ...idle };
  await poll();
  assert(!updateButton().disabled, "Restart unavailable after the recording");
  await click(find(".record-button"));
  assert(countdownTimer() && updateButton().disabled, "Restart available during a countdown");
  await click(find(".record-button"));
  assert(!updateButton().disabled, "Restart unavailable after the countdown");
  const refresh = deferred();
  mock.handlers.set("list_monitors", () => refresh.promise);
  await click(refreshMonitors());
  assert(updateButton().disabled, "Restart available during an operation");
  refresh.resolve(monitorSizes([1, 1920, 1080])());
  await settle();
  assert(!updateButton().disabled, "Restart unavailable after the operation");
}, { setup: () => { withUpdate("ready").setup(); mock.settings.start_countdown = true; } });

await test("the download page can be opened during a recording, which stays stoppable", async () => {
  await click(find(".record-button"));
  const open = deferred();
  mock.handlers.set("open_release_page", () => open.promise);
  assert(!updateButton().disabled, "Download page unavailable during a recording");
  await clickUpdate();
  await clickUpdate();
  assert(argsOf("open_release_page").length === 1, "The pending download page was requested twice");
  const stop = find(".record-button");
  assert(!stop.disabled && stop.textContent.includes("Stop recording"), "Opening the page locked the recording");
  open.reject("Could not open the release page: denied");
  await settle();
  assert(same(alerts(), ["Could not open the release page: denied"]), `Wrong errors: ${alerts()}`);
  assert(document.activeElement === updateTrigger(), "Failed opening lost focus");
  await click(stop);
  assert(alerts().length === 1, "The end of the recording hid the update error");
  await click(find(".record-button"));
  assert(!alerts().length, "The update error outlived the start of a recording");
}, withUpdate("available"));

await test("a failed restart is reported beside a recording failure and returns the focus", async () => {
  const failure = `Recording failed: Device removed / Video saved: ${savedFile}`;
  mock.status = { ...idle, error: failure, failure_serial: 1 };
  await poll();
  const restart = deferred();
  mock.handlers.set("restart_for_update", () => restart.promise);
  await clickUpdate();
  assert(updateButton().disabled && find(".record-button").disabled, "Controls stayed enabled during the restart");
  assert(same(alerts(), [failure]), "The restart hid the recording failure");
  await frame();
  assert(document.activeElement !== updateButton(), "Focus was not lost during the restart");
  restart.reject("Could not start the new version: denied");
  await settle();
  assert(document.activeElement === updateTrigger(), "The failed restart lost keyboard focus");
  await poll();
  assert(same(alerts(), [failure, "Could not start the new version: denied"]), `Wrong errors: ${alerts()}`);
  assert(revealButton(), "The saved video can no longer be shown");

  mock.handlers.set("restart_for_update", () => Promise.reject("Cannot restart while recording"));
  await clickUpdate();
  assert(same(alerts(), [failure, "Cannot restart while recording"]), "The old restart error stayed");
  mock.status = { ...idle, recording: true };
  await poll();
  assert(!alerts().length, "The restart error outlived the start of a recording");
}, withUpdate("ready"));

for (const [state, command, message] of [
  ["ready", "restart_for_update", "Could not start the new version: Access is denied. (os error 5)"],
  ["available", "open_release_page", "Could not open the release page: The specified program was not found. (os error 2)"],
]) {
  await test(`a failed ${command} is visible in the smallest window`, () => atAppSize(320, 200, async () => {
    mock.status = { ...idle, saved_path: savedFile, warning: "Cannot record audio" };
    await poll();
    const content = find(".content");
    content.scrollTop = content.scrollHeight;
    const request = deferred();
    mock.handlers.set(command, () => request.promise);
    await clickUpdate();
    await frame(); // A disabled button loses the focus only when a frame is rendered.
    request.reject(message);
    await settle();
    visibleBox(find('[role="alert"]'), content.getBoundingClientRect(), "Update error");
  }), withUpdate(state, "ja"));
}

for (const [state, command, message, shown] of [
  ["ready", "restart_for_update", "Cannot restart while recording", "録画中は再起動できません。"],
  ["ready", "restart_for_update", "Could not start the new version: No update is ready", "更新の準備ができていないため、再起動できません。"],
  ["ready", "restart_for_update", "Could not start the new version: pxlspool is closing", "pxlspool の終了処理中は再起動できません。"],
  ["ready", "restart_for_update", "Could not start the new version: os error 5", "新しいバージョンを起動できませんでした: os error 5"],
  ["available", "open_release_page", "Could not open the release page: os error 5", "ダウンロードページを開けませんでした: os error 5"],
]) {
  await test(`the update error "${message}" is translated`, async () => {
    mock.handlers.set(command, () => Promise.reject(message));
    await clickUpdate();
    assert(same(alerts(), [shown]), `Wrong translation: ${alerts()}`);
  }, withUpdate(state, "ja"));
}

await test("a failed update state request shows no error and changes nothing", async () => {
  mock.handlers.set("update_status", () => Promise.reject("IPC failed"));
  await poll();
  assert(!updatePanel() && !alerts().length, "A failed request became visible");
  mock.handlers.delete("update_status");
  mock.update = { state: "available", version: "0.5.0" };
  await poll();
  const row = updatePanel();
  mock.handlers.set("update_status", () => Promise.reject("IPC failed"));
  await poll();
  assert(row && updatePanel() === row && !alerts().length, "A failed request changed the shown update");
});

await test("a slow update request does not overlap later polls or block recording status", async () => {
  const update = deferred();
  mock.handlers.set("update_status", () => update.promise);
  const requests = argsOf("update_status").length;
  await poll();
  mock.status = { ...idle, recording: true };
  await poll();
  assert(argsOf("update_status").length === requests + 1, "Update requests overlapped");
  assert(find(".record-button").textContent.includes("Stop recording"), "A pending update blocked recording status");
  update.resolve({ state: "ready", version: "0.5.0" });
  await settle();
  assert(updateButton()?.disabled, "The completed update did not reflect the active recording");
  mock.handlers.delete("update_status");
  await poll();
  assert(argsOf("update_status").length === requests + 2 && !updatePanel(), "Polling did not resume after the response");
});

await test("a restart refused during a CLI recording leaves Stop available without focusing it", async () => {
  const request = deferred();
  mock.handlers.set("restart_for_update", () => request.promise);
  await clickUpdate();
  await frame();
  mock.status = { ...startMockRecording(), from_cli: true };
  await poll();
  const error = "Cannot restart while recording";
  request.reject(error);
  await settle();
  assert(same(alerts(), [error]) && document.activeElement === gear(), "The refusal or focus was lost");
  assert(!find(".record-button").disabled, "The CLI recording cannot be stopped");
}, withUpdate("ready"));

await test("finishing a save while recording restores focus when the locked settings close", async () => {
  await click(gear());
  const save = deferred();
  mock.handlers.set("update_settings", () => save.promise);
  await click(settingsCheckbox("Include cursor"));
  await frame();
  startMockRecording();
  await poll();
  save.resolve(hotkeyStatus());
  await settle();
  assert(document.activeElement === document.body && find(".locked-hint"), "Settings were not locked");
  completeMockRecording({ saved_path: savedFile });
  await poll();
  assert(find(".saved")?.title === savedFile && document.activeElement === gear(), "Settings lost focus on completion");
});

for (const task of ["settings", "reveal", "restart"]) {
  await test(`pending ${task} restores focus through a new result`, async () => {
    const hold = deferred();
    if (task === "settings") {
      await click(gear());
      mock.handlers.set("update_settings", () => hold.promise);
      await click(settingsCheckbox("Include cursor"));
    } else if (task === "reveal") {
      await click(find(".record-button"));
      await click(find(".record-button"));
      mock.handlers.set("reveal_in_folder", () => hold.promise);
      await click(revealButton());
    } else {
      mock.handlers.set("restart_for_update", () => hold.promise);
      await clickUpdate();
    }
    await frame();
    assert(document.activeElement === document.body, `${task} did not lose focus when disabled`);
    const path = savedFile + ".mp4";
    startMockRecording();
    completeMockRecording({ saved_path: path });
    await poll();
    if (task === "settings") hold.resolve(hotkeyStatus());
    else hold.reject(task === "reveal" ? "Could not open the save folder: denied" : "Could not start the new version: denied");
    await settle();
    assert(find(".saved")?.title === path, "The newer save was not displayed");
    if (task === "reveal") assert(!alerts().length, "An older reveal reported its error");
    const target = task === "settings" ? gear() : task === "restart" ? updateTrigger() : revealButton();
    assert(target && document.activeElement === target, `${task} lost focus to ${document.activeElement.tagName}`);
  }, withUpdate("ready"));
}

await test("a late restart failure does not scroll after focus moves to the caption", () =>
  atAppSize(320, 200, async () => {
    const request = deferred();
    mock.handlers.set("restart_for_update", () => request.promise);
    await clickUpdate();
    await frame();
    assert(document.activeElement === document.body, "Restart did not lose focus");
    const caption = find('button[aria-label="Minimize"]');
    caption.focus();
    const content = find(".content");
    content.scrollTop = 0;
    request.reject("Could not start the new version: denied");
    await settle();
    assert(alerts().length === 1 && document.activeElement === caption && content.scrollTop === 0,
      "Restart scrolled or moved focus away from the caption");
  }), withUpdate("ready"));

const localeAfterUnmount = deferred();
await test("an update request does not start after the page is destroyed", async () => {
  const requests = argsOf("update_status").length;
  assert(argsOf("system_locale").length === 1, "Initial locale request is missing");
  await unmount(component);
  component = undefined;
  localeAfterUnmount.resolve("en");
  await settle();
  assert(argsOf("update_status").length === requests, "Update requested after destruction");
}, { setup: () => { mock.handlers.set("system_locale", () => localeAfterUnmount.promise); }, ready: () => true });

await test("automatic updates that start disabled never request update status", async () => {
  await poll();
  assert(!argsOf("update_status").length && !updatePanel(), "The disabled updater requested or showed an update");
  assert(updateAnnouncer().textContent === "", "The disabled updater announced an update");
}, { setup: () => { withUpdate("ready").setup(); mock.settings.auto_update = false; } });

await test("saving automatic updates off clears the update and stops its polls until reenabled", async () => {
  mock.handlers.set("restart_for_update", () => Promise.reject("Could not start the new version: denied"));
  await clickUpdate();
  assert(alerts().length === 1, "Restart failure was not shown");
  await click(gear());
  const save = deferred();
  mock.handlers.set("update_settings", (args) => { mock.settings = { ...args.settings }; return save.promise; });
  const checkbox = autoUpdateCheckbox();
  await click(checkbox);
  assert(updateAnnouncer().textContent === updateText.en.ready[0], "The pending save cleared the update prematurely");
  save.resolve(hotkeyStatus());
  await settle();
  assert(document.activeElement === checkbox, "Disabling updates lost keyboard focus");
  assert(updateAnnouncer().textContent === "", "The successful save did not clear the announcement");
  const requests = argsOf("update_status").length;
  await click(gear());
  assert(!updatePanel() && !alerts().length, "The update button or error outlived the successful save");
  await poll();
  assert(argsOf("update_status").length === requests, "Update polling continued after disabling updates");

  mock.handlers.delete("update_settings");
  mock.update = { state: "ready", version: "0.5.1" };
  await click(gear());
  await click(autoUpdateCheckbox());
  assert(argsOf("update_status").length === requests + 1, "Enabling updates did not request a fresh status");
  await click(gear());
  assert(updateButton() && updateAnnouncer().textContent.includes("0.5.1"), "The fresh update was not shown");
}, withUpdate("ready"));

await test("a refused automatic update setting change keeps the update and polling", async () => {
  await click(gear());
  mock.handlers.set("update_settings", () => Promise.reject("Save failed"));
  const checkbox = autoUpdateCheckbox();
  await click(checkbox);
  assert(checkbox.checked && document.activeElement === checkbox, "The refusal did not restore the checkbox and focus");
  assert(same(alerts(), ["Save failed"]), "Settings save failure was not shown");
  assert(updateAnnouncer().textContent === updateText.en.ready[0], "The refused save cleared the update");
  const requests = argsOf("update_status").length;
  await click(gear());
  await poll();
  assert(updateButton() && argsOf("update_status").length === requests + 1, "The refused save stopped update polling");
}, withUpdate("ready"));

await test("a status reply sent before disabling updates cannot announce an old version after reenabling", async () => {
  const oldUpdate = deferred();
  const freshUpdate = deferred();
  mock.handlers.set("update_status", () => oldUpdate.promise);
  await poll();
  const requests = argsOf("update_status").length;
  await click(gear());
  await click(autoUpdateCheckbox());
  await click(autoUpdateCheckbox());
  mock.handlers.set("update_status", () => freshUpdate.promise);
  oldUpdate.resolve({ state: "ready", version: "0.5.0" });
  await settle();
  assert(updateAnnouncer().textContent === "", "The stale reply was announced after reenabling updates");
  assert(argsOf("update_status").length === requests + 1, "A fresh request did not follow the stale reply");
  freshUpdate.resolve({ state: "ready", version: "0.5.1" });
  await settle();
  await click(gear());
  assert(updatePanel()?.textContent.includes("0.5.1"), "The fresh update was lost");
});

for (const outcome of ["resolve", "reject"]) {
  await test(`a stale download request cannot release the newer request when it ${outcome}s`, async () => {
    const oldOpen = deferred();
    mock.handlers.set("open_release_page", () => oldOpen.promise);
    await clickUpdate();
    await click(gear());
    await click(autoUpdateCheckbox());
    await click(autoUpdateCheckbox());
    await click(gear());

    const currentOpen = deferred();
    mock.handlers.set("open_release_page", () => currentOpen.promise);
    await clickUpdate();
    assert(argsOf("open_release_page").length === 2, "The old request blocked the next update operation");
    oldOpen[outcome]("Could not open the release page: old request");
    await settle();
    assert(!alerts().length && document.activeElement === updateButton(), "The stale action showed an error or moved focus");
    await clickUpdate();
    assert(argsOf("open_release_page").length === 2, "The old request released the current request's guard");

    currentOpen.reject("Could not open the release page: current request");
    await settle();
    assert(same(alerts(), ["Could not open the release page: current request"]), "The current error was hidden");
    mock.handlers.delete("open_release_page");
    await clickUpdate();
    assert(argsOf("open_release_page").length === 3 && !alerts().length, "A finished request could not be retried");
  }, withUpdate("available"));
}

for (const [language, label, platform, terms] of [
  ["en", "Update automatically", "Win32", ["next start", "MSI", "portable", "download link"]],
  ["ja", "自動的に更新する", "Win32", ["次回の起動", "MSI", "ポータブル", "ダウンロード先"]],
  ["en", "Update automatically", "Linux x86_64", ["next start", "folder", "download link"]],
  ["ja", "自動的に更新する", "Linux x86_64", ["次回の起動", "インストール先", "ダウンロード先"]],
]) {
  await test(`automatic updates explain manual downloads and save changes in ${language} on ${platform}`, async () => {
    await click(gear(language));
    const checkbox = [...document.querySelectorAll('.checkbox-grid input[type="checkbox"]')].at(-1);
    assert(checkbox.labels[0].textContent.trim() === label && checkbox.checked, "Option missing, misplaced or off by default");
    const description = document.getElementById(checkbox.getAttribute("aria-describedby"));
    assert(description?.getClientRects().length &&
      ["GitHub", ...terms].every((term) => description.textContent.includes(term)), "Update hint missing or incorrect");
    await atAppSize(320, 200, async () => {
      assert(description.scrollWidth <= description.clientWidth &&
        description.scrollHeight <= description.clientHeight, "Update hint clipped");
    });
    const off = await oneSettingsSave(() => click(checkbox));
    assert(off.auto_update === false && !checkbox.checked, "Switching off was not saved");
    assert(document.activeElement === checkbox, "The save lost keyboard focus");
    const on = await oneSettingsSave(() => click(checkbox));
    assert(on.auto_update === true && checkbox.checked, "Switching on was not saved");
  }, { setup: () => { mock.settings.language = language; mock.platform = platform; } });
}

for (const ratio of [1, 1.5]) {
  await overlayTest(`the bottom-edge dimensions stay visible beside the toolbar at ${ratio * 100}% scale`, async () => {
    await drag([innerWidth - 84, innerHeight - 6], [innerWidth, innerHeight]);
    await frame(); // Let the measured badge and toolbar sizes update their positions.
    const bounds = surface().getBoundingClientRect();
    const badge = find(".badge");
    const dimensions = visibleBox(badge, bounds, "Region dimensions badge");
    const toolbar = visibleBox(find(".toolbar"), bounds, "Region toolbar");
    assert(!overlap(dimensions, toolbar), "Dimensions overlap the region toolbar");
    const hit = document.elementFromPoint(dimensions.left + dimensions.width / 2, dimensions.top + dimensions.height / 2);
    assert(surface().contains(hit) && !badge.contains(hit), "Pointer hit the dimensions badge instead of the overlay");
  }, ratio);
}

await test("localized diagnostics match Rust messages and preserve file details", () => checkDiagnostics(assert));
await test("saved video paths are taken only from errors that name one", () => checkSavedVideoPaths(assert));

await test("Japanese recording status preserves the warning values, save path and announcement", async () => {
  const warning = "The recording is expected to exceed 4 GiB (about 5.2 GiB at the limit of 3600 seconds). Review --max-duration";
  mock.status = { ...idle, recording: true, warning };
  await poll();
  const visible = find(".warning").textContent;
  assert(["録画", "5.2 GiB", "3600 秒", "--max-duration"].every((word) => visible.includes(word)), "Size warning lost information");
  assert(announced() === `録画中 ${visible}`, "Localized warning not announced");
  const path = "C:\\Videos\\Already recording.mp4";
  mock.status = { ...idle, saved_path: path, stopped_by_time_limit: true };
  await poll();
  assert(announced().includes("制限時間") && announced().endsWith(path), "Saved path or cause lost");
  assert(announced() === squash(find(".saved").textContent), "Saved announcement differs from visible text");
}, { setup: japaneseSettings });

await test("translated errors retain raw identity across polls and language changes", async () => {
  const error = "Already recording";
  mock.handlers.set("start_recording", () => failMockStart(error));
  await click(find(".record-button"));
  assert(find('[role="alert"]')?.textContent === "すでに録画中です。", "Start error not translated");
  await click(find('button[aria-label="設定"]'));
  await poll();
  assert(find(".settings-page"), "Repeated translated error stole focus");
  await changeLanguage("en");
  await click(gear());
  assert(find('[role="alert"]')?.textContent === error, "Existing error did not switch to English");
}, { setup: japaneseSettings });

await overlayTest("Japanese region keyboard feedback matches the confirmed physical pixels", async () => {
  assert(document.documentElement.lang === "ja" && document.title === "録画範囲の選択", "Wrong overlay language or title");
  assert(surface().getAttribute("aria-label") === "録画範囲の選択", "Missing localized overlay name");
  assert(find(".hint-keys")?.textContent.includes("Ctrl+矢印キー"), "Missing resize shortcut");
  const hint = find("#region-hint").textContent;
  assert(["Delete", "Z を押している間", "左上", "8 倍", "開き直す"].every((part) => hint.includes(part)),
    "Missing clear and magnifier instructions in Japanese");
  assert(toolbarButton("キャンセル") && toolbarButton("確定")?.disabled, "Overlay actions not translated");
  assert(announced().includes("録画範囲が選択されていません"), "Missing initial feedback");
  await press("ArrowRight");
  assert(announced().includes("X 120、Y 80") && announced().includes("幅 240、高さ 160"), "Wrong position or size");
  window.dispatchEvent(new Event("region-snapshot-ended"));
  await settle();
  assert(find("#region-hint").textContent.includes("拡大表示を利用できません。選択画面を開き直してください。"),
    "Snapshot invalidation did not show the Japanese recovery hint");
  assert(same(await confirmed(), { x: 120, y: 80, width: 240, height: 160 }), "Wrong region payload");
}, 1, () => "width=480&height=320&lang=ja");

await overlayTest("the shortcut hint moves to the bottom only while the selection needs its place", async () => {
  const hint = () => visibleBox(find(".hint"), surface().getBoundingClientRect(), "Shortcut hint");
  const { left, right, bottom, height } = hint();
  const center = (left + right) / 2;
  for (const [label, top, end, place] of [
    ["a region under the hint", 40, 160, "bottom"],
    ["dimensions under the hint", bottom + 14, bottom + 60, "bottom"],
    ["a region clear of the hint", bottom + 60, bottom + 120, "top"],
    ["a toolbar at the bottom", 40, innerHeight - 24 - height - 12, "top"],
    ["a full-height region", 0, innerHeight, "top"],
  ]) {
    await press("Delete");
    await drag([center - 100, top], [center + 100, end]);
    await frame(); // Let the measured sizes update the positions.
    const box = hint();
    assert((box.top > innerHeight / 2 ? "bottom" : "top") === place, `The hint is not at the ${place} for ${label}`);
    if (place === "bottom") {
      for (const part of [".selection", ".badge", ".toolbar"]) {
        assert(!overlap(box, find(part).getBoundingClientRect()), `The hint covers ${part} for ${label}`);
      }
    }
  }
  const covered = hint();
  const handle = find('[data-handle="n"]');
  handle.style.top = `${covered.top + covered.height / 2}px`;
  assert(document.elementFromPoint(center, covered.top + covered.height / 2) === handle, "The hint blocks a handle");
});

await overlayTest("a full-screen confirmed region can be cleared and redrawn", async () => {
  const width = innerWidth - innerWidth % 2;
  const height = innerHeight - innerHeight % 2;
  assertSelection({ x: 0, y: 0, width, height }, "Restored full screen");
  assert(!toolbarButton("Confirm").disabled && announced().includes("X 0, Y 0"), "Restored region was not available immediately");
  await press("Delete");
  assert(!find(".selection") && toolbarButton("Confirm").disabled && !finishes().length, "Delete did not clear the draft");
  assert(announced().includes("No region selected"), "Clearing did not announce an empty selection");
  await drag([110, 120], [250, 200]);
  assert(same(await confirmed(), { x: 110, y: 120, width: 140, height: 80 }), "Redraw did not replace the initial region");
}, 1, () => {
  const width = innerWidth - innerWidth % 2;
  const height = innerHeight - innerHeight % 2;
  return `width=${width}&height=${height}&x=0&y=0&w=${width}&h=${height}`;
});

for (const [reason, rect] of [
  ["missing coordinates", "x=0&w=300&h=300"],
  ["odd dimensions", "x=0&y=0&w=301&h=300"],
  ["outside the display", "x=200&y=0&w=300&h=300"],
]) {
  await overlayTest(`restoring a region with ${reason} opens an empty picker`, () => {
    assert(!find(".selection") && toolbarButton("Confirm").disabled, "The picker accepted an invalid initial region");
  }, 1, () => `width=480&height=320&${rect}`);
}

await overlayTest("a small region can be moved from its center and resized from a corner", async () => {
  await drag([104, 124], [124, 154]);
  assertSelection({ x: 120, y: 150, width: 8, height: 8 }, "Move");
  await drag([128, 158], [148, 178]);
  assertSelection({ x: 120, y: 150, width: 28, height: 28 }, "Resize");
}, 1, () => "x=100&y=120&w=8&h=8");

function loupeFrame(red) {
  const rgba = new Uint8ClampedArray(20 * 20 * 4);
  rgba.set([red, 40, 60, 255], (10 * 20 + 10) * 4);
  return rgba.buffer;
}

function loupeCenterPixel() {
  const canvas = find(".loupe canvas");
  assert(canvas, "Magnifier did not display its sample");
  return Array.from(canvas.getContext("2d").getImageData(10, 10, 1, 1).data);
}

await overlayTest("holding Z magnifies the restored corner and follows keyboard and pointer moves in physical pixels", async () => {
  const initial = { x: 151, y: 121, width: 400, height: 200 };
  assertSelection(initial, "Restored physical pixels");
  const hint = find("#region-hint").textContent;
  assert(["Delete", "Hold Z", "top-left", "8×", "Reopen"].every((part) => hint.includes(part)), "Missing magnifier or redraw instructions");
  mock.handlers.set("region_loupe", ({ x }) => loupeFrame(x));

  await hold("Z", { shiftKey: true });
  assert(same(argsOf("region_loupe")[0], { x: 151, y: 121 }), "The magnifier did not sample the restored physical corner");
  assert(same(loupeCenterPixel(), [151, 40, 60, 255]), "The canvas did not render the returned RGBA pixels");
  const loupe = find(".loupe");
  const preview = visibleBox(loupe, surface().getBoundingClientRect(), "Magnifier");
  const canvas = find(".loupe canvas");
  const image = canvas.getBoundingClientRect();
  assert(preview.left > initial.x / 1.5 && getComputedStyle(loupe).pointerEvents === "none", "The magnifier blocked the selection corner");
  assert(Math.abs(image.width * 1.5 - 160) < 0.1 && Math.abs(image.height * 1.5 - 160) < 0.1, "The magnifier is not 8×");
  assert(Math.abs(parseFloat(getComputedStyle(loupe, "::before").left) - image.width / 2) < 0.1 &&
    Math.abs(parseFloat(getComputedStyle(loupe, "::after").top) - image.height / 2) < 0.1,
    "The crosshair missed the boundary between pixels");

  await press("ArrowRight");
  assert(same(argsOf("region_loupe").at(-1), { x: 152, y: 121 }) &&
    same(loupeCenterPixel(), [152, 40, 60, 255]), "Keyboard movement did not refresh the sample");
  await drag([150, 130], [170, 150]);
  assert(same(argsOf("region_loupe").at(-1), { x: 182, y: 151 }) &&
    same(loupeCenterPixel(), [182, 40, 60, 255]), "Pointer movement did not refresh the sample");
  await release("z");
  assert(!find(".loupe"), "Releasing Z kept the magnifier visible");
  assert(same(await confirmed(), { ...initial, x: 182, y: 151 }), "Magnification changed the confirmed region");
}, 1.5, () => "width=900&height=640&x=151&y=121&w=400&h=200");

await overlayTest("the key in the place of Z magnifies on a layout without Latin letters", async () => {
  mock.handlers.set("region_loupe", () => loupeFrame(7));
  // On a German layout the same key types Y.
  await hold("y", { code: "KeyZ" });
  assert(!find(".loupe"), "Another Latin letter opened the magnifier");
  keyEvent(document.activeElement, "keyup", "y", { code: "KeyZ" });
  await settle();
  await hold("\u044f", { code: "KeyZ" });
  assert(same(loupeCenterPixel(), [7, 40, 60, 255]), "The Cyrillic key did not open the magnifier");
  keyEvent(document.activeElement, "keyup", "\u044f", { code: "KeyZ" });
  await settle();
  assert(!find(".loupe"), "Releasing the Cyrillic key kept the magnifier visible");
  assert(same(await confirmed(), { x: 101, y: 120, width: 240, height: 200 }), "Magnification changed the confirmed region");
}, 1, () => "width=900&height=640&x=101&y=120&w=240&h=200");

await overlayTest("Z that was pressed before the selector opened shows the magnifier", async () => {
  mock.handlers.set("region_loupe", () => loupeFrame(7));
  await hold("z", { repeat: true });
  assert(find(".loupe"), "The held key did not open the magnifier");
  await hold("z", { repeat: true });
  assert(argsOf("region_loupe").length === 1, "A repeat took another sample");
}, 1, () => "x=100&y=100&w=240&h=200");

await overlayTest("the toolbar does not cover the magnifier", async () => {
  mock.handlers.set("region_loupe", () => loupeFrame(7));
  await hold("z");
  const loupe = find(".loupe");
  const { left, top, width, height } = loupe.getBoundingClientRect();
  const center = [left + width / 2, top + height / 2];
  assert(document.elementFromPoint(...center).closest(".toolbar"), "The toolbar is not at the magnifier");
  loupe.style.pointerEvents = "auto";
  assert(loupe.contains(document.elementFromPoint(...center)), "The toolbar covers the magnifier");
}, 1, () => `x=100&y=100&w=${Math.floor((innerWidth - 108) / 2) * 2}&h=${Math.floor(innerHeight / 4) * 2 - 128}`);

await overlayTest("slow magnifier replies coalesce moves and skip queued samples on release", async () => {
  const first = deferred();
  const second = deferred();
  mock.handlers.set("region_loupe", ({ x }) => x === 100 ? first.promise : second.promise);
  await hold("z");
  for (let i = 0; i < 20; i++) await press("ArrowRight");
  assert(argsOf("region_loupe").length === 2, `Sent ${argsOf("region_loupe").length} requests while blocked`);
  mock.handlers.set("region_loupe", ({ x }) => loupeFrame(x));
  second.resolve(loupeFrame(101));
  await settle();
  assert(argsOf("region_loupe").length === 3 && loupeCenterPixel()[0] === 120, "Latest corner not drawn");
  const pending = deferred();
  mock.handlers.set("region_loupe", () => pending.promise);
  await press("ArrowRight");
  await press("ArrowRight");
  await release("z");
  pending.resolve(loupeFrame(121));
  first.resolve(loupeFrame(100));
  await settle();
  assert(!find(".loupe") && argsOf("region_loupe").length === 4, "Resampled after release");
}, 1, () => "x=100&y=120&w=240&h=200");

await overlayTest("the magnifier discards stale samples and stays usable after a failed sample", async () => {
  const old = deferred();
  mock.handlers.set("region_loupe", () => old.promise);
  await hold("z");
  mock.handlers.set("region_loupe", () => loupeFrame(7));
  await press("ArrowRight");
  assert(same(loupeCenterPixel(), [7, 40, 60, 255]), "The newer sample was not drawn");
  old.resolve(loupeFrame(1));
  await settle();
  assert(same(loupeCenterPixel(), [7, 40, 60, 255]), "A stale reply replaced the current sample");
  const failed = deferred();
  mock.handlers.set("region_loupe", () => failed.promise);
  await press("ArrowDown");
  assert(same(loupeCenterPixel(), [7, 40, 60, 255]), "The magnifier flickered while a sample was pending");
  failed.reject("Snapshot unavailable");
  await settle();
  assert(!find(".loupe") && !alerts().length, "Sampling failure kept stale pixels or reported a selection error");
  assert(find("#region-hint").textContent.includes("Magnifier unavailable"), "The sampling failure did not update the hint");
  mock.handlers.set("region_loupe", () => loupeFrame(8));
  await press("ArrowRight");
  assert(same(loupeCenterPixel(), [8, 40, 60, 255]), "Editing after a failure did not recover magnification");
  assert(find("#region-hint").textContent.includes("Hold Z"), "Successful sampling did not restore the shortcut hint");
  await release("z");
  assert(same(await confirmed(), { x: 102, y: 121, width: 240, height: 200 }), "Sampling failure prevented confirmation");
}, 1, () => "x=100&y=120&w=240&h=200");

for (const [reason, end] of [
  ["key release", () => release("z")],
  ["window blur", () => window.dispatchEvent(new Event("blur"))],
  ["cancellation", () => press("Escape")],
]) {
  await overlayTest(`a magnifier reply cannot restore the loupe after ${reason}`, async () => {
    const pending = deferred();
    mock.handlers.set("region_loupe", () => pending.promise);
    await hold("z");
    assert(argsOf("region_loupe").length === 1, "The magnifier request was not sent");
    await end();
    pending.resolve(loupeFrame(6));
    await settle();
    assert(!find(".loupe"), "A late response restored the magnifier");
    if (reason === "cancellation") {
      assert(same(finishes(), [null]), "The restored region could not be cancelled");
    }
  }, 1, () => "x=100&y=120&w=240&h=200");
}

await overlayTest("snapshot invalidation removes the magnifier before acknowledging the recorder", async () => {
  mock.handlers.set("region_loupe", () => loupeFrame(7));
  await hold("z");
  const pending = deferred();
  mock.handlers.set("region_loupe", () => pending.promise);
  await press("ArrowRight");
  assert(argsOf("region_loupe").length === 2 && same(loupeCenterPixel(), [7, 40, 60, 255]),
    "No magnifier was visible with a sample pending");

  const visibleAtAck = [];
  mock.handlers.set("region_loupe_hidden", () => {
    visibleAtAck.push(find(".loupe") !== null);
    return Promise.reject("Acknowledgment failed");
  });
  window.dispatchEvent(new Event("region-snapshot-ended"));
  await tick();
  assert(!find(".loupe") && find("#region-hint").textContent.includes("Magnifier unavailable. Reopen the picker to refresh."),
    "Snapshot invalidation kept the magnifier or omitted the recovery hint");
  await new Promise((resolve) => requestAnimationFrame(resolve));
  assert(!visibleAtAck.length, "The picker acknowledged before a frame could paint");
  await frame();
  assert(same(visibleAtAck, [false]), "The recorder did not receive one acknowledgment with the magnifier hidden");

  pending.resolve(loupeFrame(6));
  await hold("z");
  assert(!find(".loupe") && argsOf("region_loupe").length === 2, "An invalidated snapshot was displayed or sampled again");
  await press("Escape");
  assert(same(finishes(), [null]) && !alerts().length, "Acknowledgment failure prevented cancellation");
}, 1, () => "x=100&y=120&w=240&h=200");

for (const ratio of [1, 1.5, 2]) {
  // Fit an even physical display inside the test viewport at each scale.
  const cssWidth = Math.floor(innerWidth / 4) * 4;
  const cssHeight = Math.floor(innerHeight / 4) * 4;
  const width = cssWidth * ratio;
  const height = cssHeight * ratio;
  const first = [0, 0];
  const last = [cssWidth - 1, cssHeight - 1];
  const bounds = `width=${width}&height=${height}`;

  for (const [corner, start, end] of [
    ["top left", first, last],
    ["bottom right", last, first],
  ]) {
    await overlayTest(`region drag from the ${corner} covers the display at ${ratio * 100}% scale`, async () => {
      await drag(start, end);
      const expected = { x: 0, y: 0, width, height };
      assertSelection(expected, "whole display");
      assert(same(await confirmed(), expected), "Confirmation did not cover the display");
    }, ratio, () => bounds);
  }

  await overlayTest(`region drag that starts at the far corner stays flush with it at ${ratio * 100}% scale`, async () => {
    // (100, 80) is an even physical point at every tested scale.
    await drag(last, [100, 80]);
    const [x, y] = [100 * ratio, 80 * ratio];
    assertSelection({ x, y, width: width - x, height: height - y }, "from the far corner");
  }, ratio, () => bounds);

  for (const [handle, end, offset, expected] of [
    ["se", last, 3, { x: 102, y: 122, width: width - 102, height: height - 122 }],
    ["nw", first, -3, { x: 0, y: 0, width: 300, height: 280 }],
  ]) {
    await overlayTest(`region handle ${handle} reaches the display edge at ${ratio * 100}% scale`, async () => {
      const box = find(`[data-handle="${handle}"]`).getBoundingClientRect();
      const start = [box.left + box.width / 2 + offset, box.top + box.height / 2 + offset];
      const target = await drag(start, end);
      assert(target.dataset.handle === handle, `Drag missed the ${handle} handle`);
      assertSelection(expected, "edge");
    }, ratio, () => `${bounds}&x=101&y=121&w=200&h=160`);
  }
}

await overlayTest("region drag within the display rounds the size down to even", async () => {
  await drag([101, 121], [300, 280]);
  assertSelection({ x: 101, y: 121, width: 198, height: 158 }, "interior drag");
});

await overlayTest("region drag selects even physical pixels at 150% scale", async () => {
  const maxX = Math.round(innerWidth * 1.5);
  const maxY = Math.round(innerHeight * 1.5);
  // Dragging past the edge clamps to the display: (400, 300) is physical (600, 450).
  await drag([400, 300], [innerWidth + 40, innerHeight + 40]);
  const toEdge = { x: 600, y: 450, width: Math.floor((maxX - 600) / 2) * 2, height: Math.floor((maxY - 450) / 2) * 2 };
  assertSelection(toEdge, "past edge");
  // Start (101, 51) is physical (152, 77).
  // End (300.9, 201.7) is physical (451, 303): odd 299 × 226 floors to 298 × 226.
  await drag([101, 51], [300.9, 201.7]);
  const expected = { x: 152, y: 77, width: 298, height: 226 };
  assertSelection(expected, "drag");
  await press("Enter");
  assert(finishes().length === 1 && same(finishes()[0], expected), `Wrong payload: ${JSON.stringify(finishes())}`);
}, 1.5);

// The passed size is 3 and 5 physical pixels smaller than innerWidth/innerHeight × 1.5 would give.
const passedWidth = () => Math.round(innerWidth * 1.5) - 3;
const passedHeight = () => Math.round(innerHeight * 1.5) - 5;
await overlayTest("region bounds use the passed physical display size at 150% scale", async () => {
  // (400, 300) is physical (600, 450); the far corner clamps to the passed size, not the CSS size.
  await drag([400, 300], [innerWidth + 40, innerHeight + 40]);
  const region = await confirmed();
  const [maxX, maxY] = [passedWidth(), passedHeight()];
  assertEvenWithin(region, maxX, maxY, "edge");
  // The region stays flush with the edge it was dragged to, so an odd distance moves its start.
  const width = Math.floor((maxX - 600) / 2) * 2;
  const height = Math.floor((maxY - 450) / 2) * 2;
  const expected = { x: maxX - width, y: maxY - height, width, height };
  assert(same(region, expected), `Wrong payload: ${JSON.stringify(region)} expected ${JSON.stringify(expected)}`);
}, 1.5, () => `width=${passedWidth()}&height=${passedHeight()}`);

await overlayTest("region handle drag and keyboard growth stay even within the display at 150% scale", async () => {
  const maxX = Math.round(innerWidth * 1.5);
  const maxY = Math.round(innerHeight * 1.5);
  // Physical (150, 150) to (450, 360): 300 × 210.
  await drag([100, 100], [300, 240]);
  assertSelection({ x: 150, y: 150, width: 300, height: 210 }, "drawn");
  // Move the south-east handle by an odd physical delta (+31, +21): 331 × 231 floors to 330 × 230.
  const se = find('[data-handle="se"]').getBoundingClientRect();
  const [hx, hy] = [se.left + se.width / 2, se.top + se.height / 2];
  const [px, py] = [Math.round(hx * 1.5), Math.round(hy * 1.5)];
  await drag([hx, hy], [(px + 31) / 1.5, (py + 21) / 1.5]);
  assertSelection({ x: 150, y: 150, width: 330, height: 230 }, "handle");
  // Move against the bottom-right edge, then left to an odd x within 20 pixels of the edge.
  const box = find(".selection").getBoundingClientRect();
  await drag([box.left + box.width / 2, box.top + box.height / 2], [innerWidth + 500, innerHeight + 500]);
  await press("ArrowLeft", { shiftKey: true });
  let x = maxX - 330 - 10;
  if (x % 2 === 0) {
    await press("ArrowLeft");
    x -= 1;
  }
  assert(x % 2 === 1, `Start x ${x} is not odd`);
  await press("ArrowRight", { ctrlKey: true, shiftKey: true });
  const region = await confirmed();
  assertEvenWithin(region, maxX, maxY, "Ctrl+Shift+Arrow");
  const expected = { x, y: maxY - 230, width: Math.floor((maxX - x) / 2) * 2, height: 230 };
  assert(expected.width > 330, "Keyboard growth did not grow the box");
  assert(same(region, expected), `Wrong payload: ${JSON.stringify(region)} expected ${JSON.stringify(expected)}`);
}, 1.5);

for (const handle of ["nw", "n", "ne", "e", "se", "s", "sw", "w"]) {
  await overlayTest(`region handle ${handle} resizes only its edges`, async () => {
    await drag([100, 100], [300, 240]);
    const box = find(`[data-handle="${handle}"]`).getBoundingClientRect();
    const [x, y] = [box.left + box.width / 2, box.top + box.height / 2];
    const target = await drag([x, y], [x - 20, y + 30]);
    assert(target.dataset.handle === handle, `Pointer hit ${target.className}, not the handle`);
    const left = handle.includes("w") ? 80 : 100;
    const right = handle.includes("e") ? 280 : 300;
    const top = handle.includes("n") ? 130 : 100;
    const bottom = handle.includes("s") ? 270 : 240;
    assertSelection({ x: left, y: top, width: right - left, height: bottom - top }, handle);
  });
}

await overlayTest("region drag inside moves and drag outside redraws, within the display", async () => {
  await drag([100, 100], [300, 240]);
  const target = await drag([200, 170], [250, 130]);
  assert(target === find(".selection"), "Pointer did not hit the selection");
  assertSelection({ x: 150, y: 60, width: 200, height: 140 }, "move");
  await drag([250, 130], [-500, -500]);
  assertSelection({ x: 0, y: 0, width: 200, height: 140 }, "move past top left");
  await drag([100, 70], [innerWidth + 500, innerHeight + 500]);
  assertSelection({ x: innerWidth - 200, y: innerHeight - 140, width: 200, height: 140 }, "move past bottom right");
  const se = find('[data-handle="se"]').getBoundingClientRect();
  await drag([se.left + 1, se.top + 1], [innerWidth + 50, innerHeight + 50]);
  assertSelection({ x: innerWidth - 200, y: innerHeight - 140, width: 200, height: 140 }, "resize past edge");
  await drag([100, 100], [300, 240]);
  const outside = await drag([500, 400], [450, 350]);
  assert(!outside.closest(".selection, .toolbar"), "Redraw started on the selection");
  assertSelection({ x: 450, y: 350, width: 50, height: 50 }, "redraw");
});

await overlayTest("a second contact cannot replace or end a region drag", async () => {
  const first = { pointerType: "touch", pointerId: 11 };
  const second = { pointerType: "touch", pointerId: 12, isPrimary: false };
  // Synthetic touch contacts are not registered with the browser's pointer capture implementation.
  surface().setPointerCapture = () => {};
  pointer(surface(), "pointerdown", 100, 100, first);
  pointer(surface(), "pointermove", 180, 140, first);
  pointer(surface(), "pointerdown", 300, 250, second);
  pointer(surface(), "pointermove", 400, 350, second);
  pointer(surface(), "pointercancel", 400, 350, second);
  pointer(surface(), "pointermove", 300, 240, first);
  pointer(surface(), "pointerup", 300, 240, first);
  await settle();
  assertSelection({ x: 100, y: 100, width: 200, height: 140 }, "original contact");
});

await overlayTest("an off-center handle drag can extend to the display edge", async () => {
  await drag([100, 100], [300, 240]);
  const target = await drag([303, 170], [innerWidth + 20, 170]);
  assert(target.dataset.handle === "e", "Drag missed the east handle");
  assertSelection({ x: 100, y: 100, width: Math.floor((innerWidth - 100) / 2) * 2, height: 140 }, "edge");
});

await overlayTest("region keyboard moves, resizes and confirms once", async () => {
  await drag([100, 100], [300, 240]);
  await press("ArrowRight");
  assertSelection({ x: 101, y: 100, width: 200, height: 140 }, "Arrow");
  await press("ArrowDown", { shiftKey: true });
  assertSelection({ x: 101, y: 110, width: 200, height: 140 }, "Shift+Arrow");
  await press("ArrowRight", { ctrlKey: true });
  assertSelection({ x: 101, y: 110, width: 202, height: 140 }, "Ctrl+Arrow");
  await press("ArrowDown", { ctrlKey: true, shiftKey: true });
  assertSelection({ x: 101, y: 110, width: 202, height: 160 }, "Shift+Ctrl+Arrow");
  await press("ArrowLeft", { ctrlKey: true, shiftKey: true });
  assertSelection({ x: 101, y: 110, width: 182, height: 160 }, "Shift+Ctrl+Arrow shrink");
  await press("Enter");
  await click(toolbarButton("Confirm"));
  await press("Enter");
  const expected = { x: 101, y: 110, width: 182, height: 160 };
  assert(finishes().length === 1 && same(finishes()[0], expected), `Wrong confirmations: ${JSON.stringify(finishes())}`);
});

for (const modifiers of [{}, { shiftKey: true }, { ctrlKey: true }, { ctrlKey: true, shiftKey: true }]) {
  const keys = [modifiers.ctrlKey && "Ctrl", modifiers.shiftKey && "Shift", "ArrowRight"].filter(Boolean).join("+");
  await overlayTest(`region first ${keys} without a selection creates a centered half-size selection`, async () => {
    const width = Math.max(2, Math.floor(innerWidth / 2 / 2) * 2);
    const height = Math.max(2, Math.floor(innerHeight / 2 / 2) * 2);
    const centered = { x: Math.floor((innerWidth - width) / 2), y: Math.floor((innerHeight - height) / 2), width, height };
    await press("ArrowRight", modifiers);
    assertSelection(centered, "created");
    await press("ArrowRight", modifiers);
    const moved = modifiers.ctrlKey
      ? { ...centered, width: width + (modifiers.shiftKey ? 20 : 2) }
      : { ...centered, x: centered.x + (modifiers.shiftKey ? 10 : 1) };
    assertSelection(moved, "second press");
    assert(finishes().length === 0, "Arrow keys sent a result");
  });
}

await overlayTest("region keyboard edits expose physical position and size with instructions", async () => {
  const status = find('.overlay [role="status"]');
  assert(status?.getAttribute("aria-live") === "polite" && status.getAttribute("aria-atomic") === "true", "Selection status is not announced as a complete result");
  assert(status.textContent.includes("No region selected"), "Initial status does not explain the missing selection");
  const hint = find(`#${surface().getAttribute("aria-describedby")}`)?.textContent;
  for (const instruction of ["arrow keys", "create", "Arrows to move", "Ctrl+arrows to resize", "Shift", "Enter", "Esc"]) {
    assert(hint?.includes(instruction), `Missing keyboard instruction: ${instruction}`);
  }
  const maxX = Math.round(innerWidth * 1.5);
  const maxY = Math.round(innerHeight * 1.5);
  const width = Math.floor(maxX / 2 / 2) * 2;
  const height = Math.floor(maxY / 2 / 2) * 2;
  const expected = { x: Math.floor((maxX - width) / 2), y: Math.floor((maxY - height) / 2), width, height };
  const assertFeedback = (label) => {
    assertSelection(expected, label);
    assert(status.textContent.includes(`X ${expected.x}, Y ${expected.y}`), `${label}: missing physical position`);
    assert(status.textContent.includes(`Width ${expected.width}, height ${expected.height} physical pixels`), `${label}: missing physical size`);
  };
  await press("ArrowRight");
  assertFeedback("created");
  await press("ArrowRight");
  expected.x += 1;
  assertFeedback("moved");
  await press("ArrowDown", { ctrlKey: true, shiftKey: true });
  expected.height += 20;
  assertFeedback("resized");
  assert(same(await confirmed(), expected), "Accessible feedback changed the confirmed geometry");
}, 1.5);

await overlayTest("region pointer edits announce at drag end rather than on each move", async () => {
  const status = find('.overlay [role="status"]');
  const before = status.textContent;
  pointer(document.elementFromPoint(100, 100), "pointerdown", 100, 100);
  pointer(surface(), "pointermove", 200, 180);
  await settle();
  assertSelection({ x: 100, y: 100, width: 100, height: 80 }, "during drag");
  assert(status.textContent === before, "Pointer movement announced an intermediate selection");
  pointer(surface(), "pointermove", 300, 240);
  await settle();
  assert(status.textContent === before, "Further pointer movement announced an intermediate selection");
  pointer(surface(), "pointerup", 310, 250);
  await settle();
  assert(status.textContent.includes("X 100, Y 100") && status.textContent.includes("Width 210, height 150 physical pixels"), "Drag completion did not announce the selection");
  assert(same(await confirmed(), { x: 100, y: 100, width: 210, height: 150 }), "Release position was ignored");
});

for (const [mode, at, cursor] of [
  ["drawing", [500, 400], "crosshair"], ["moving", [200, 170], "move"],
  ["nw", [100, 100], "nwse-resize"], ["n", [200, 100], "ns-resize"], ["ne", [300, 100], "nesw-resize"],
  ["e", [300, 170], "ew-resize"], ["se", [300, 240], "nwse-resize"], ["s", [200, 240], "ns-resize"],
  ["sw", [100, 240], "nesw-resize"], ["w", [100, 170], "ew-resize"],
]) {
  await overlayTest(`the ${cursor} cursor stays while the region drag is ${mode}`, async () => {
    const cursorOf = (element) => getComputedStyle(element).cursor;
    await drag([100, 100], [300, 240]);
    const target = document.elementFromPoint(...at);
    assert(cursorOf(target) === cursor, `Wrong cursor before the drag: ${cursorOf(target)}`);
    pointer(target, "pointerdown", ...at);
    pointer(surface(), "pointermove", at[0] + 30, at[1] + 30);
    await settle();
    // The overlay captures the pointer, so its cursor is the one shown.
    assert(cursorOf(surface()) === cursor, `Wrong cursor during the drag: ${cursorOf(surface())}`);
    pointer(surface(), "pointerup", at[0] + 30, at[1] + 30);
    await settle();
    assert(cursorOf(surface()) === "crosshair", "The cursor stayed after the drag");
  });
}

await overlayTest("a held arrow key announces the region once, after the release or a pause", async () => {
  const status = find('.overlay [role="status"]');
  await press("ArrowRight");
  const before = status.textContent;
  for (let step = 0; step < 60; step++) await hold("ArrowRight", { repeat: step > 0 });
  assert(status.textContent === before, "A repeated step was announced");
  await press("ArrowRight");
  const released = status.textContent;
  assert(released !== before, "The release announced nothing");
  await hold("ArrowRight");
  assert(status.textContent === released, "The step was announced at once");
  await new Promise((r) => setTimeout(r, 400));
  assert(status.textContent !== released, "The pause announced nothing");
});

await overlayTest("reload keys and the page menu cannot drop the drawn region", async () => {
  await drag([100, 100], [300, 240]);
  for (const [key, modifiers] of [["F5", {}], ["r", { ctrlKey: true }]]) {
    assert((await hold(key, modifiers)).defaultPrevented, `${key} would reload the page`);
  }
  assert(!contextMenu(surface()), "The page menu can reload the page");
});

await test("main window prevents only repeated Enter activation on buttons during an observed press", async () => {
  const button = find(".record-button");
  button.focus();
  assert(!(await hold("Enter")).defaultPrevented, "The initial Enter was prevented");
  assert((await hold("Enter", { repeat: true })).defaultPrevented, "Held Enter could activate the button again");
  assert(!keyEvent(document.body, "keydown", "Enter", { repeat: true }).defaultPrevented, "Enter on the body was prevented");
  assert(!(await hold(" ", { repeat: true })).defaultPrevented && !(await hold("ArrowRight", { repeat: true })).defaultPrevented,
    "A non-Enter key was prevented");
  await release("Enter", document.body);
  assert(!(await hold("Enter", { repeat: true })).defaultPrevented, "Keyup did not clear the observed press");
  window.dispatchEvent(new Event("blur"));
  assert(!(await hold("Enter", { repeat: true })).defaultPrevented, "The initial Enter after blur was prevented");
  assert((await hold("Enter", { repeat: true })).defaultPrevented, "The new press could activate the button twice");
  await click(button);
  assert(argsOf("start_recording").length === 1, "Direct button activation was blocked");
});

for (const label of ["Confirm", "Cancel"]) {
  await overlayTest(`region Enter activates ${label} once on release`, async () => {
    await drag([100, 100], [300, 240]);
    toolbarButton(label).focus();
    assert((await hold("Enter")).defaultPrevented && (await hold("Enter", { repeat: true })).defaultPrevented,
      "Enter could trigger the button's native action");
    assert(!finishes().length, "Enter submitted before it was released");
    assert((await release("Enter")).defaultPrevented, "Enter release retained its native action");
    const expected = label === "Cancel" ? null : { x: 100, y: 100, width: 200, height: 140 };
    assert(finishes().length === 1 && same(finishes()[0], expected), `Wrong submission: ${JSON.stringify(finishes())}`);
  });
}

await overlayTest("region Enter ignores an unavailable, interrupted or retargeted press", async () => {
  await hold("Enter");
  await press("ArrowRight");
  await release("Enter");
  assert(find(".selection") && !finishes().length, "An Enter pressed without a selection confirmed it later");

  assert((await hold("Enter", { repeat: true })).defaultPrevented, "A repeat arriving on its own was not prevented");
  await release("Enter");
  assert(!finishes().length, "A repeat-only Enter confirmed the selection");

  await hold("Enter");
  window.dispatchEvent(new Event("blur"));
  await release("Enter");
  assert(!finishes().length, "An Enter interrupted by blur confirmed the selection");

  await hold("Enter");
  toolbarButton("Cancel").focus();
  await release("Enter");
  assert(!finishes().length, "Moving focus changed which action Enter would submit");

  surface().focus();
  await hold("Enter");
  await drag([100, 100], [200, 180]);
  await release("Enter");
  assert(!finishes().length, "Starting a drag did not clear the earlier Enter press");
});

await overlayTest("region Escape cancels", async () => {
  await drag([100, 100], [300, 240]);
  await press("Escape");
  assert(finishes().length === 1 && finishes()[0] === null, "Escape did not cancel");
});

await overlayTest("region Escape on the page body cancels before the overlay has focus", async () => {
  surface().blur();
  assert(document.activeElement === document.body, "Overlay kept focus");
  await pressOn(document.body, "Escape");
  assert(finishes().length === 1 && finishes()[0] === null, `Escape did not cancel: ${JSON.stringify(finishes())}`);
});

await overlayTest("region Enter can start on the surface and confirm on release on the body", async () => {
  await drag([100, 100], [300, 240]);
  assert((await hold("Enter")).defaultPrevented && !finishes().length, "The surface confirmed before Enter was released");
  surface().blur();
  assert(document.activeElement === document.body, "Overlay kept focus");
  await release("Enter");
  const expected = { x: 100, y: 100, width: 200, height: 140 };
  assert(finishes().length === 1 && same(finishes()[0], expected), `Wrong confirmations: ${JSON.stringify(finishes())}`);
});

await overlayTest("region cancel button cancels once", async () => {
  await click(toolbarButton("Cancel"));
  await press("Escape");
  assert(finishes().length === 1 && finishes()[0] === null, "Cancel button did not cancel once");
});

for (const [language, label, error] of [
  ["en", "Confirm", "Could not send the region selection. Try again."],
  ["ja", "確定", "範囲の選択結果を送信できませんでした。もう一度お試しください。"],
]) {
  await overlayTest(`region confirmation errors can be retried without changing the selection in ${language}`, async () => {
    const x = Math.floor(innerWidth / 2) - 60;
    const expected = { x, y: 20, width: 140, height: 64 };
    await drag([x, 20], [x + 140, 84]);
    const confirm = toolbarButton(label);
    const request = deferred();
    mock.handlers.set("finish_region_select", () => request.promise);
    await click(confirm);
    assert(document.activeElement === confirm && !confirm.disabled && confirm.getAttribute("aria-disabled") === "true",
      "A pending confirmation lost focus or stayed available");
    confirm.click();
    await press("Escape");
    await press("ArrowRight");
    await drag([360, 300], [450, 390]);
    assert(finishes().length === 1 && same(finishes()[0], expected), "A pending confirmation sent another request or the wrong selection");
    assertSelection(expected, "Pending confirmation");
    await hold("Enter");
    request.reject("IPC failed with a long detail that belongs in the console");
    await settle();
    await release("Enter");
    assert(finishes().length === 1, "Enter pressed while sending retried after the rejection");
    await frame();
    const alert = find('[role="alert"]');
    const hint = find("#region-hint");
    assert(alert?.textContent.trim() === error && hint.classList.contains("visually-hidden") &&
      surface().getAttribute("aria-describedby") === hint.id, "The short alert or accessible hint is missing");
    const bounds = surface().getBoundingClientRect();
    const message = visibleBox(alert, bounds, "Region retry message");
    const dimensions = visibleBox(find(".badge"), bounds, "Region dimensions badge");
    const toolbar = visibleBox(find(".toolbar"), bounds, "Region toolbar");
    assert(message.top >= Math.max(dimensions.bottom, toolbar.bottom), "The retry message was not placed below the top controls");
    assert(document.activeElement === confirm && confirm.getAttribute("aria-disabled") === "false", "Failure lost focus or prevented retry");

    const retry = deferred();
    mock.handlers.set("finish_region_select", () => retry.promise);
    await click(confirm);
    assert(!find('[role="alert"]'), "Retry kept the old alert");
    retry.reject("IPC failed with a long detail that belongs in the console");
    await settle();
    const nextAlert = find('[role="alert"]');
    assert(nextAlert?.textContent.trim() === error && nextAlert !== alert, "An identical failure was not announced again");
    pointer(find(".selection"), "pointerdown", x + 30, 44);
    pointer(surface(), "pointerup", x + 30, 44);
    await settle();
    assert(find('[role="alert"]') === nextAlert, "A click without editing cleared the retry message");
    await press("ArrowRight");
    const edited = { ...expected, x: x + 1 };
    assertSelection(edited, "Edit after an error");
    assert(!alerts().length && hint.classList.contains("hint"), "An arrow edit did not restore the ordinary hint");
    mock.handlers.delete("finish_region_select");
    await click(confirm);
    assert(finishes().length === 3 && same(finishes()[0], expected) && same(finishes()[1], expected) &&
      same(finishes()[2], edited) && !alerts().length,
      "Retry lost the selection or kept the failure");
  }, 1, () => `lang=${language}`);
}

await overlayTest("Escape releases an active region drag and a failed cancellation permits a new drag", async () => {
  let captured;
  const released = [];
  surface().setPointerCapture = (id) => { captured = id; };
  surface().hasPointerCapture = (id) => captured === id;
  surface().releasePointerCapture = (id) => { released.push(id); captured = undefined; };
  pointer(surface(), "pointerdown", 100, 100);
  pointer(surface(), "pointermove", 300, 240);
  const expected = { x: 100, y: 100, width: 200, height: 140 };
  await press("ArrowRight", { ctrlKey: true });
  assertSelection(expected, "Keyboard during drag");
  await press("Enter");
  toolbarButton("Confirm").click();
  assert(!finishes().length, "A drag was confirmed before it ended");

  const request = deferred();
  mock.handlers.set("finish_region_select", () => request.promise);
  await press("Escape");
  assert(same(finishes(), [null]) && same(released, [1]) && !surface().classList.contains("dragging"),
    "Cancel did not release the drag and send a single request");
  request.reject("IPC failed");
  await settle();
  const alert = find('[role="alert"]');
  assert(alert, "Cancel rejection did not show an alert");
  assert((await hold("Escape", { repeat: true })).defaultPrevented, "Repeat Escape was not prevented");
  await release("Escape");
  assert(finishes().length === 1 && find('[role="alert"]') === alert, "Held Escape retried the failed cancellation");
  assertSelection(expected, "Failed cancellation");

  await drag([350, 300], [450, 390]);
  assertSelection({ x: 350, y: 300, width: 100, height: 90 }, "New drag after cancellation failed");
  assert(!alerts().length && find("#region-hint").classList.contains("hint"), "A new drag did not restore the hint");
  mock.handlers.delete("finish_region_select");
  await press("Escape");
  assert(same(finishes(), [null, null]) && !alerts().length, "Cancellation could not be retried");
});

await overlayTest("a failed cancellation without a selection puts the retry message above the docked buttons", async () => {
  mock.handlers.set("finish_region_select", () => Promise.reject("IPC failed"));
  await press("Escape");
  await frame();
  const bounds = surface().getBoundingClientRect();
  const message = visibleBox(find('[role="alert"]'), bounds, "Region retry message");
  const toolbar = visibleBox(find(".toolbar"), bounds, "Docked region toolbar");
  const confirm = toolbarButton("Confirm");
  assert(message.bottom <= toolbar.top && !find(".selection") && !find(".badge"), "The message overlapped the empty picker controls");
  assert(confirm.disabled && !confirm.hasAttribute("aria-disabled"), "Empty selection had conflicting Confirm states");
  await press("ArrowRight");
  assert(find(".selection") && !alerts().length && find("#region-hint").classList.contains("hint"), "The first edit did not restore the hint");
});

await overlayTest("region retry message fits between controls near opposite edges", async () => {
  const x = Math.floor(innerWidth / 2) - 60;
  await drag([x, 20], [x + 140, innerHeight - 4]);
  mock.handlers.set("finish_region_select", () => Promise.reject("IPC failed"));
  await press("Enter");
  await frame();
  const bounds = surface().getBoundingClientRect();
  const message = visibleBox(find('[role="alert"]'), bounds, "Region retry message");
  const dimensions = visibleBox(find(".badge"), bounds, "Region dimensions badge");
  const toolbar = visibleBox(find(".toolbar"), bounds, "Region toolbar");
  assert(message.top >= dimensions.bottom && message.bottom <= toolbar.top, "The retry message overlapped the edge controls");
});

await overlayTest("region confirm is disabled without a selection; controls are named", async () => {
  assert(toolbarButton("Confirm")?.disabled, "Confirm enabled without a selection");
  await press("Enter");
  assert(finishes().length === 0, "Enter confirmed without a selection");
  for (const button of document.querySelectorAll(".overlay button")) {
    assert((button.getAttribute("aria-label") || button.textContent).trim(), "Button without a name");
  }
  assert(surface().getAttribute("aria-label"), "Overlay without a name");
  await drag([100, 100], [300, 240]);
  assert(!toolbarButton("Confirm").disabled, "Confirm disabled with a selection");
});

const edge = (selector) => { const { outlineStyle, outlineWidth } = getComputedStyle(find(selector)); return { outlineStyle, outlineWidth }; };
const probeBackground = (value) => {
  const probe = document.createElement("div");
  probe.style.background = value;
  document.body.append(probe);
  const color = getComputedStyle(probe).backgroundColor;
  probe.remove();
  return color;
};

await overlayTest("region selection edge has no outline in normal display", async () => {
  await press("ArrowRight");
  assert(find(".selection"), "Selection missing");
  assert(edge(".selection").outlineStyle === "none", `Normal display gained an outline: ${JSON.stringify(edge(".selection"))}`);
});

function assertCheckedSegmentSelected() {
  const faces = [...document.querySelectorAll(".segment input")].map((input) => ({
    checked: input.checked, background: getComputedStyle(input.nextElementSibling).backgroundColor,
  }));
  const checked = faces.find((face) => face.checked);
  const unchecked = faces.find((face) => !face.checked);
  assert(checked && unchecked, "Segments missing");
  assert(checked.background === probeBackground("SelectedItem"), `Checked segment is not SelectedItem: ${checked.background}`);
  assert(checked.background !== unchecked.background, "Checked segment looks like an unchecked one");
}

await test("forced colors highlight the checked capture mode", async () => {
  assertCheckedSegmentSelected();
}, { forcedOnly: true });

await test("forced colors keep the checked capture mode highlighted while recording", async () => {
  await click(find(".record-button"));
  assert(find("fieldset.target").disabled, "Recording did not disable the capture mode controls");
  assertCheckedSegmentSelected();
}, { forcedOnly: true });

await test("forced colors keep the update text and an enabled action apart from the page", async () => {
  const color = (element, property) => getComputedStyle(element)[property];
  await click(updateTrigger());
  assert(color(updatePanel(), "color") === probeBackground("CanvasText"), "Update text has no system color");
  const button = updateButton();
  assert(color(button, "borderTopStyle") === "solid" && color(button, "borderTopColor") !== probeBackground("Canvas"),
    "The action has no visible border");
  mock.status = { ...idle, recording: true };
  await poll();
  assert(button.disabled && color(button, "color") === probeBackground("GrayText"), "A disabled action looks enabled");
}, { ...withUpdate("ready"), forcedOnly: true });

await overlayTest("forced colors draw an outline around the region selection", async () => {
  await press("ArrowRight");
  const { outlineStyle, outlineWidth } = edge(".selection");
  assert(outlineStyle === "solid" && parseFloat(outlineWidth) > 0, `Selection edge not visible: ${outlineStyle} ${outlineWidth}`);
}, 1, () => "", true);

await fetch("/ui-result", { method: "POST", body: JSON.stringify({ forcedColors: forced, tests: results }) });
