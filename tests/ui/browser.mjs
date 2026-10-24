import { mount, unmount, tick } from "svelte";
import Page from "../../src/routes/+page.svelte";
import { mock, reset, idle } from "./tauri.mjs";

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
const gear = () => find('button[aria-label="Settings"]');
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
let component;
const results = [];
async function test(name, run) {
  try {
    reset();
    component = mount(Page, { target: find("#app") });
    await settle();
    assert(find(".record-button")?.disabled === false, "Initialization did not finish");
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
  }
}

for (const focusInside of [true, false]) {
  await test(`delayed start failure visible; focus ${focusInside ? "inside settings" : "on caption"}`, async () => {
    const start = deferred();
    mock.handlers.set("start_recording", () => start.promise);
    await click(find(".record-button"));
    assert(!gear().disabled, "Navigation disabled during start");
    await click(gear());
    assert(find("fieldset.settings").disabled, "Settings enabled during start");
    const caption = find('button[aria-label="Minimize"]');
    if (!focusInside) caption.focus();
    mock.status = { ...idle, error: "Start failed" };
    start.reject("Start failed");
    await settle();
    await poll(); // The backend repeats the same failure after the direct rejection.
    assert(find(".main-view"), "Start failure stayed hidden on settings after matching status");
    assert(find('[role="alert"]')?.textContent === "Start failed", "Start failure missing");
    assert(document.activeElement === (focusInside ? gear() : caption), "Incorrect focus after start failure");
    await click(gear());
    await poll();
    assert(find(".settings-page"), "Repeated failure forced main page again");
  });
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
  begin.resolve();
  await settle();
  assert(mock.calls.filter((c) => c === "end_hotkey_capture").length === initialEnds + 1, "Cancellation did not restore hotkey");
  assert(button.textContent.includes("Ctrl+Shift+F9"), "Stale begin result revived capture");
});

await test("unmount restores hotkey after pending capture", async () => {
  await click(gear());
  const begin = deferred();
  mock.handlers.set("begin_hotkey_capture", () => begin.promise);
  await click(find(".hotkey-capture"));
  const before = mock.calls.length;
  await unmount(component);
  component = undefined;
  begin.resolve();
  await settle();
  assert(mock.calls.slice(before).includes("end_hotkey_capture"), "Disposal did not restore hotkey");
});

await test("ordinary settings save preserves control focus", async () => {
  await click(gear());
  const save = deferred();
  mock.handlers.set("update_settings", () => save.promise);
  const checkbox = find('.checkbox input[type="checkbox"]');
  await click(checkbox);
  assert(find("fieldset.settings").disabled, "Save did not disable settings");
  save.resolve();
  await settle();
  assert(document.activeElement === checkbox, "Ordinary save lost keyboard focus");
});

for (const destination of ["main", "caption"]) {
  await test(`settings save preserves navigation to ${destination}`, async () => {
    await click(gear());
    const save = deferred();
    mock.handlers.set("update_settings", () => save.promise);
    await click(find('.checkbox input[type="checkbox"]'));
    const target = destination === "main" ? gear() : find('button[aria-label="Minimize"]');
    await click(target);
    save.resolve();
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

await fetch("/ui-result", { method: "POST", body: JSON.stringify(results) });
