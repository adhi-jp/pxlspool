import assert from "node:assert/strict";
import { chromium } from "playwright-core";

async function lastCall(page, command) {
  return page.evaluate((name) => window.pickerMock.invocations.findLast((call) => call.command === name)?.args, command);
}

async function assertSelection(page, id, value) {
  const picker = page.locator(`#${id}:not(:open):enabled`);
  assert.equal(await picker.inputValue(), String(value), `Closed ${id} picker has the wrong value`);
  const label = picker.locator(":scope > button > :not(svg)");
  await label.waitFor();
  const option = picker.locator(`option[value="${value}"]`);
  assert.equal((await label.textContent()).trim(), (await option.textContent()).trim(),
    `Closed ${id} picker shows the wrong label`);
}

async function clickOption(page, id, value, expected = value) {
  const picker = page.locator(`#${id}`);
  assert.equal(await picker.evaluate((select) => getComputedStyle(select).appearance), "base-select",
    `${id} picker must use the customizable select in Edge`);
  assert.notEqual(await picker.inputValue(), String(value), `${id} option is already selected`);
  // selectOption() skips the mouse interaction that used to reset the value before change.
  await picker.click();
  const openPicker = page.locator(`#${id}:open`);
  await openPicker.locator(`option[value="${value}"]`).click();
  await assertSelection(page, id, expected);
}

const pickerTests = [
  ["monitor", async (page) => {
    await assertSelection(page, "monitor", 1);
    for (const monitor_index of [2, 1]) {
      await clickOption(page, "monitor", monitor_index);
      assert.deepEqual((await lastCall(page, "set_hotkey_target"))?.target, { kind: "monitor", monitor_index });
    }
  }],
  ["window", async (page) => {
    await page.getByText("ウィンドウ", { exact: true }).click();
    await assertSelection(page, "window", 42);
    await clickOption(page, "window", 43);
    assert.deepEqual((await lastCall(page, "set_hotkey_target"))?.target, { kind: "window", hwnd: 43 });
  }],
  ["Custom after a failed save", async (page) => {
    await page.getByRole("button", { name: "設定", exact: true }).click();
    await page.evaluate(() => {
      window.pickerMock.handlers.set("update_settings", () => Promise.reject("Save failed"));
    });
    await clickOption(page, "preset", "custom", "standard");
    await page.getByRole("alert").waitFor();
    assert.equal((await lastCall(page, "update_settings")).settings.video_bitrate_kbps, 15000);
    await page.evaluate(() => window.pickerMock.handlers.delete("update_settings"));
    await clickOption(page, "preset", "custom");
    assert.equal(await page.locator("#video-bitrate").inputValue(), "15000");
    assert.equal(await page.evaluate(() => window.pickerMock.settings.video_bitrate_kbps), 15000);
  }],
];

for (const [id, before, after] of [
  ["preset", "standard", "high"],
  ["fps", 60, 30],
  ["codec", "h264", "hevc"],
  ["language", "system", "en"],
]) {
  pickerTests.push([id, async (page) => {
    await page.getByRole("button", { name: "設定", exact: true }).click();
    await assertSelection(page, id, before);
    await clickOption(page, id, after);
    assert.equal(await page.evaluate((key) => window.pickerMock.settings[key], id), after, `Failed to save ${id}`);
    if (id === "language") await page.getByRole("heading", { name: "Settings", exact: true }).waitFor();
  }]);
}

const interactionTests = pickerTests.map(([id, run]) => [`[picker] selecting ${id} by clicking an option`, run]);
for (const input of ["mouse", "Space"]) {
  interactionTests.push([`[record] releasing ${input} cannot act on a different session`, async (page) => {
    const button = page.locator(".record-button");
    await page.evaluate(() => Object.assign(window.pickerMock.status, { recording: true, session_serial: 1 }));
    await page.locator(".record-button.stop").waitFor();
    if (input === "mouse") {
      await button.hover();
      await page.mouse.down();
      await page.evaluate(() => Object.assign(window.pickerMock.status, { recording: false }));
      await page.locator(".record-button:not(.stop)").waitFor();
      await page.mouse.up();
    } else {
      await button.focus();
      await page.keyboard.down("Space");
      await page.evaluate(() => Object.assign(window.pickerMock.status, { session_serial: 2, warning: "New session" }));
      await page.getByText("New session", { exact: true }).waitFor();
      await page.keyboard.up("Space");
    }
    assert.equal(await lastCall(page, "start_recording"), undefined);
    assert.equal(await lastCall(page, "stop_recording"), undefined);
    await button.press("Space");
    assert.ok(await lastCall(page, input === "mouse" ? "start_recording" : "stop_recording"));
  }]);
}

export async function runPickerTests(url, executablePath) {
  const browser = await chromium.launch({ executablePath, args: ["--disable-gpu", "--disable-background-networking"] });
  const tests = [];
  try {
    for (const [name, run] of interactionTests) {
      const page = await browser.newPage({ viewport: { width: 640, height: 336 } });
      page.setDefaultTimeout(5000);
      try {
        await page.goto(url);
        await page.locator('html[lang="ja"] .record-button:enabled').waitFor();
        await run(page);
        tests.push({ name, ok: true });
      } catch (error) {
        tests.push({ name, ok: false, error: String(error.stack || error) });
      } finally {
        await page.close();
      }
    }
  } finally {
    await browser.close();
  }
  return tests;
}
