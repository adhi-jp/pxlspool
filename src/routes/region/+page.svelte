<script lang="ts">
  import { invoke } from "@tauri-apps/api/core";
  import { onDestroy, onMount, tick } from "svelte";
  import { catalogs, resolveLocale } from "$lib/i18n";
  import { blockReloadMenu, isReloadKey } from "$lib/reload";

  // The selection is in physical pixels from this screen (= monitor) top-left. Width and height are even.
  type Rect = { x: number; y: number; width: number; height: number };
  type Point = { x: number; y: number };
  // CSS px, unlike Rect.
  type Box = { left: number; top: number; width: number; height: number };
  type Drag = { pointerId: number; mode: string; start: Point; origin: Rect | null };
  type EnterTarget = HTMLButtonElement | "surface";

  // 8 handles with their cursors. Each moves the edges for the directions (n/s/e/w) in its name.
  const handles: Record<string, string> = {
    nw: "nwse-resize",
    n: "ns-resize",
    ne: "nesw-resize",
    e: "ew-resize",
    se: "nwse-resize",
    s: "ns-resize",
    sw: "nesw-resize",
    w: "ew-resize",
  };
  const arrows: Record<string, Point> = {
    ArrowLeft: { x: -1, y: 0 },
    ArrowRight: { x: 1, y: 0 },
    ArrowUp: { x: 0, y: -1 },
    ArrowDown: { x: 0, y: 1 },
  };
  // Gap to the badge and toolbar placed beside the selection, and margin from the screen edges (CSS px).
  const gap = 8;
  const margin = 8;
  const hintMargin = 24;
  const loupePixels = 20;
  const loupeZoom = 8;
  const query = new URLSearchParams(location.search);
  const locale = resolveLocale(query.get("lang"));
  const messages = catalogs[locale];

  let innerWidth = $state(window.innerWidth);
  let innerHeight = $state(window.innerHeight);
  let dpr = $state(window.devicePixelRatio);
  // A CSS viewport rounded at fractional scale can differ from the physical monitor size.
  const boundsWidth = queryInteger("width");
  const boundsHeight = queryInteger("height");
  let maxX = $derived(boundsWidth || Math.round(innerWidth * dpr));
  let maxY = $derived(boundsHeight || Math.round(innerHeight * dpr));
  const initial = initialSelection();
  let selection = $state.raw<Rect | null>(initial);
  let selectionAnnouncement = $state(initial ? messages.regionAnnouncement(initial) : messages.regionEmptyAnnouncement);
  let drag = $state.raw<Drag | null>(null);
  // The pointer capture makes the overlay choose the cursor during a drag.
  let dragCursor = $derived(drag && (drag.mode === "move" ? "move" : handles[drag.mode]));
  let surface = $state<HTMLElement>();
  let badgeWidth = $state(0);
  let badgeHeight = $state(0);
  let toolbarWidth = $state(0);
  let toolbarHeight = $state(0);
  let hintWidth = $state(0);
  let hintHeight = $state(0);
  let finishErrorHeight = $state(0);
  let finished = $state(false);
  let finishError = $state(0);
  let failureCount = 0;
  let disposed = false;
  let enterPress: EnterTarget | null | undefined;
  let announceTimer: ReturnType<typeof setTimeout> | undefined;
  let loupeHeld = false;
  let loupeStatus = $state<"unavailable" | "ended">();
  let loupeRequest = 0;
  let samplesInFlight = 0;
  let samplePending = false;
  let loupeImage = $state.raw<ImageData>();
  let loupeSize = $derived(loupePixels * loupeZoom / dpr);

  // CSS px for display. The badge and the sent values use the physical pixels of selection as is.
  let box = $derived(
    selection && {
      left: selection.x / dpr,
      top: selection.y / dpr,
      width: selection.width / dpr,
      height: selection.height / dpr,
    },
  );
  let toolbarAbove = $derived(
    !!box && box.top + box.height + gap + toolbarHeight > innerHeight - margin,
  );
  // The toolbar goes outside the bottom-right; above if it does not fit below; inside bottom-right if not above either.
  let toolbarPosition = $derived.by(() => {
    if (!box) return undefined;
    const bottom = box.top + box.height;
    let top = toolbarAbove ? box.top - gap - toolbarHeight : bottom + gap;
    if (top < margin) top = bottom - gap - toolbarHeight;
    return {
      left: clamp(box.left + box.width - toolbarWidth, margin, innerWidth - toolbarWidth - margin),
      top: clamp(top, margin, innerHeight - toolbarHeight - margin),
    };
  });
  let badgePosition = $derived.by(() => {
    if (!box || !toolbarPosition) return undefined;
    const left = clamp(box.left, margin, innerWidth - badgeWidth - margin);
    const maxTop = innerHeight - badgeHeight - margin;
    const above = box.top - gap - badgeHeight;
    let top = clamp(!toolbarAbove && above >= margin ? above : box.top + gap, margin, maxTop);
    const toolbarBottom = toolbarPosition.top + toolbarHeight;

    // When both elements run out of room below the selection, clear the toolbar first.
    if (isNear(
      { left, top, width: badgeWidth, height: badgeHeight },
      { ...toolbarPosition, width: toolbarWidth, height: toolbarHeight },
    )) {
      const aboveToolbar = toolbarPosition.top - gap - badgeHeight;
      top = clamp(aboveToolbar >= margin ? aboveToolbar : toolbarBottom + gap, margin, maxTop);
    }
    return { left, top };
  });
  // The hint goes to the bottom while the selection needs its place, unless it would cover something there too.
  let hintAtBottom = $derived.by(() => {
    if (!box || !badgePosition || !toolbarPosition) return false;
    const badge = { ...badgePosition, width: badgeWidth, height: badgeHeight };
    const toolbar = { ...toolbarPosition, width: toolbarWidth, height: toolbarHeight };
    const hint = { left: (innerWidth - hintWidth) / 2, top: hintMargin, width: hintWidth, height: hintHeight };
    const bottomHint = { ...hint, top: innerHeight - hintMargin - hintHeight };
    return [box, badge].some((part) => isNear(part, hint)) &&
      ![box, badge, toolbar].some((part) => isNear(part, bottomHint));
  });
  let finishErrorTop = $derived.by(() => {
    if (!toolbarPosition || !badgePosition) return margin;
    const badge = { top: badgePosition.top, bottom: badgePosition.top + badgeHeight };
    const toolbar = { top: toolbarPosition.top, bottom: toolbarPosition.top + toolbarHeight };
    const [first, second] = badge.top <= toolbar.top ? [badge, toolbar] : [toolbar, badge];
    const bottom = Math.max(first.bottom, second.bottom);
    // Keep the alert clear of both controls, even when only an unpadded gap fits.
    for (const spacing of [gap, 0]) {
      if (margin + finishErrorHeight + spacing <= first.top) return margin;
      if (bottom + spacing + finishErrorHeight <= innerHeight - margin) return bottom + spacing;
      if (first.bottom + 2 * spacing + finishErrorHeight <= second.top) return first.bottom + spacing;
    }
    return margin;
  });

  // Focus the drag surface for screen readers. Key input is handled for the whole window, so
  // keys work right after opening even if focus from before showing does not carry over.
  onMount(() => {
    document.documentElement.lang = locale;
    surface?.focus();
    window.addEventListener("region-snapshot-ended", endSnapshot);
    return () => window.removeEventListener("region-snapshot-ended", endSnapshot);
  });
  onDestroy(() => {
    disposed = true;
    samplePending = false;
    loupeRequest++;
    clearTimeout(announceTimer);
  });

  function queryInteger(name: string) {
    const value = Number(query.get(name) || NaN);
    return Number.isSafeInteger(value) && value >= 0 ? value : undefined;
  }

  function initialSelection(): Rect | null {
    const x = queryInteger("x");
    const y = queryInteger("y");
    const width = queryInteger("w");
    const height = queryInteger("h");
    if (x === undefined || y === undefined || !width || !height || width % 2 !== 0 || height % 2 !== 0 ||
        x + width > maxX || y + height > maxY) return null;
    return { x, y, width, height };
  }

  function clamp(value: number, min: number, max: number) {
    return Math.min(Math.max(value, min), max);
  }

  function isNear(a: Box, b: Box) {
    return a.left < b.left + b.width + gap && a.left + a.width + gap > b.left &&
      a.top < b.top + b.height + gap && a.top + a.height + gap > b.top;
  }

  function even(value: number) {
    return Math.floor(value / 2) * 2;
  }

  function pointOf(event: PointerEvent): Point {
    return {
      x: Math.round(event.clientX * dpr),
      y: Math.round(event.clientY * dpr),
    };
  }

  // [position, length] with the start point fixed and the distance from it rounded down to even.
  function span(from: number, to: number) {
    const size = even(Math.abs(to - from));
    return [to < from ? from - size : from, size];
  }

  // The last position that a pointer reaches before the far edge. At 200% scale it is two pixels away.
  function lastPosition(limit: number) {
    return Math.min(limit, Math.round((Math.ceil(limit / dpr) - 1) * dpr));
  }

  function drawnSpan(start: number, end: number, limit: number) {
    const last = lastPosition(limit);
    // A drag that starts at the last position belongs to the edge as well.
    const from = start >= last ? limit : clamp(start, 0, limit);
    // Keep the moving edge flush even when the distance is odd.
    if (end <= 0) return span(0, from);
    if (end >= last) return span(limit, from);
    return span(from, clamp(end, 0, limit));
  }

  function resized(origin: Rect, handle: string, point: Point, dx: number, dy: number): Rect {
    let { x, y, width, height } = origin;
    const right = x + width;
    const bottom = y + height;
    // Ignore the grab offset at the screen edge.
    if (handle.includes("w")) {
      [x, width] = point.x <= 0 ? span(0, right) : span(right, clamp(x + dx, 0, right - 2));
    }
    if (handle.includes("e")) {
      [x, width] = point.x >= lastPosition(maxX) ? span(maxX, x) : span(x, clamp(right + dx, x + 2, maxX));
    }
    if (handle.includes("n")) {
      [y, height] = point.y <= 0 ? span(0, bottom) : span(bottom, clamp(y + dy, 0, bottom - 2));
    }
    if (handle.includes("s")) {
      [y, height] = point.y >= lastPosition(maxY) ? span(maxY, y) : span(y, clamp(bottom + dy, y + 2, maxY));
    }
    return { x, y, width, height };
  }

  function hideLoupe() {
    loupeHeld = false;
    samplePending = false;
    loupeRequest++;
    loupeImage = undefined;
  }

  async function endSnapshot() {
    loupeStatus = "ended";
    hideLoupe();
    await tick();
    if (disposed) return;
    // Give the updated editor a chance to paint before acknowledging to the recorder.
    await new Promise<void>((resolve) => {
      requestAnimationFrame(() => requestAnimationFrame(() => resolve()));
    });
    if (!disposed) await invoke("region_loupe_hidden").catch(() => {});
  }

  async function sampleLoupe() {
    const request = ++loupeRequest;
    samplePending = false;
    if (!loupeHeld || !selection) {
      loupeImage = undefined;
      return;
    }
    // Let a fresh sample overtake a slow one, but never queue a whole drag.
    if (samplesInFlight >= 2) {
      samplePending = true;
      return;
    }
    samplesInFlight++;
    const { x, y } = selection;
    try {
      const pixels = await invoke<ArrayBuffer>("region_loupe", { x, y });
      if (request === loupeRequest) {
        loupeImage = new ImageData(new Uint8ClampedArray(pixels), loupePixels, loupePixels);
        loupeStatus = undefined;
      }
    } catch {
      // Sampling is optional. Leave the editor usable when the snapshot is unavailable.
      if (request === loupeRequest) {
        loupeImage = undefined;
        loupeStatus = "unavailable";
      }
    } finally {
      samplesInFlight--;
      if (samplePending) void sampleLoupe();
    }
  }

  async function finish(region: Rect | null) {
    enterPress = undefined;
    if (finished || (region !== null && drag)) return;
    finished = true;
    finishError = 0;
    hideLoupe();
    if (drag) {
      const { pointerId } = drag;
      drag = null;
      if (surface?.hasPointerCapture(pointerId)) surface.releasePointerCapture(pointerId);
      announceSelection();
    }
    try {
      await invoke("finish_region_select", { region });
    } catch (error) {
      console.error(error);
      if (disposed) return;
      finished = false;
      finishError = ++failureCount;
    }
  }

  function updateSelection(next: Rect | null) {
    const cornerChanged = selection?.x !== next?.x || selection?.y !== next?.y;
    if (finishError && (cornerChanged || selection?.width !== next?.width || selection?.height !== next?.height)) {
      finishError = 0;
    }
    selection = next;
    if (loupeHeld && cornerChanged) void sampleLoupe();
  }

  function handlePointerDown(event: PointerEvent) {
    const target = event.target as Element;
    if (finished || drag || event.button !== 0 || target.closest(".toolbar")) return;
    enterPress = undefined;
    const handle = target.closest<HTMLElement>("[data-handle]")?.dataset.handle;
    const inside = selection !== null && target.closest(".selection") !== null;
    clearTimeout(announceTimer);
    drag = {
      pointerId: event.pointerId,
      mode: handle ?? (inside ? "move" : "draw"),
      start: pointOf(event),
      origin: selection,
    };
    surface?.setPointerCapture(event.pointerId);
  }

  function handlePointerMove(event: PointerEvent) {
    if (drag?.pointerId !== event.pointerId) return;
    const { mode, start, origin } = drag;
    const point = pointOf(event);
    const dx = point.x - start.x;
    const dy = point.y - start.y;
    if (mode === "draw") {
      const [x, width] = drawnSpan(start.x, point.x, maxX);
      const [y, height] = drawnSpan(start.y, point.y, maxY);
      updateSelection(width >= 2 && height >= 2 ? { x, y, width, height } : null);
    } else if (origin && mode === "move") {
      updateSelection({
        ...origin,
        x: clamp(origin.x + dx, 0, maxX - origin.width),
        y: clamp(origin.y + dy, 0, maxY - origin.height),
      });
    } else if (origin) {
      updateSelection(resized(origin, mode, point, dx, dy));
    }
  }

  // Do not update the announcement while dragging; report the physical pixel values when the action ends.
  function announceSelection() {
    clearTimeout(announceTimer);
    announceTimer = undefined;
    selectionAnnouncement = selection
      ? messages.regionAnnouncement(selection)
      : messages.regionEmptyAnnouncement;
  }

  // A held arrow key repeats faster than a screen reader can speak.
  function announceSoon() {
    clearTimeout(announceTimer);
    announceTimer = setTimeout(announceSelection, 300);
  }

  function enterTargetFor(target: EventTarget | null): EnterTarget | null {
    if (finished) return null;
    const canConfirm = selection !== null && drag === null;
    if (target instanceof HTMLButtonElement) {
      const action = target.dataset.regionAction;
      return action === "cancel" || (action === "confirm" && canConfirm) ? target : null;
    }
    return canConfirm ? "surface" : null;
  }

  // A layout without Latin letters has no Z, so use the key in its place. On a Latin layout
  // that key can be another letter.
  function isLoupeKey({ key, code }: KeyboardEvent) {
    return key.toLowerCase() === "z" || (code === "KeyZ" && !/^[a-z]$/i.test(key));
  }

  function handleKeyup(event: KeyboardEvent) {
    if (isLoupeKey(event) && loupeHeld) {
      event.preventDefault();
      hideLoupe();
      return;
    }
    if (event.key === "Enter") {
      event.preventDefault();
      const target = enterPress;
      enterPress = undefined;
      if (target && target === enterTargetFor(event.target)) {
        if (target instanceof HTMLButtonElement) target.click();
        else if (selection) void finish(selection);
      }
      return;
    }
    if (arrows[event.key] && announceTimer !== undefined) announceSelection();
  }

  function endDrag(event: PointerEvent) {
    if (drag?.pointerId !== event.pointerId) return;
    // The last movement may arrive only with the release. Capture loss
    // and cancellation do not carry a reliable endpoint.
    if (event.type === "pointerup") {
      const point = pointOf(event);
      if (point.x !== drag.start.x || point.y !== drag.start.y || selection !== drag.origin) {
        handlePointerMove(event);
      }
    }
    announceSelection();
    drag = null;
  }

  function handleKeydown(event: KeyboardEvent) {
    if (isReloadKey(event)) event.preventDefault();
    if (isLoupeKey(event) && !event.ctrlKey && !event.altKey && !event.metaKey) {
      event.preventDefault();
      // Take a repeat as well, because the key can go down before this window has the focus.
      if (!finished && loupeStatus !== "ended" && !loupeHeld) {
        loupeHeld = true;
        void sampleLoupe();
      }
      return;
    }
    if (event.key === "Delete") {
      event.preventDefault();
      if (!event.repeat && !finished && !drag && selection) {
        enterPress = undefined;
        updateSelection(null);
        announceSelection();
        surface?.focus();
      }
      return;
    }
    if (event.key === "Escape") {
      event.preventDefault();
      if (!event.repeat) void finish(null);
      return;
    }
    if (event.key === "Enter") {
      event.preventDefault();
      // Submit on release so a held key cannot reopen the selector on the main window.
      if (!event.repeat && enterPress === undefined) enterPress = enterTargetFor(event.target);
      return;
    }
    const arrow = arrows[event.key];
    if (!arrow) return;
    event.preventDefault();
    if (finished || drag) return;
    // With no selection, the first arrow key makes a centered region of half the width and height (keyboard-only selection).
    if (!selection) {
      const width = Math.max(2, even(maxX / 2));
      const height = Math.max(2, even(maxY / 2));
      updateSelection({
        x: Math.floor((maxX - width) / 2),
        y: Math.floor((maxY - height) / 2),
        width,
        height,
      });
      announceSoon();
      return;
    }
    const { x, y, width, height } = selection;
    if (event.ctrlKey) {
      // Ctrl+arrow resizes the right and bottom edges in even steps.
      const step = event.shiftKey ? 20 : 2;
      updateSelection({
        x,
        y,
        width: clamp(width + arrow.x * step, 2, even(maxX - x)),
        height: clamp(height + arrow.y * step, 2, even(maxY - y)),
      });
    } else {
      const step = event.shiftKey ? 10 : 1;
      updateSelection({
        x: clamp(x + arrow.x * step, 0, maxX - width),
        y: clamp(y + arrow.y * step, 0, maxY - height),
        width,
        height,
      });
    }
    announceSoon();
  }
</script>

<svelte:head>
  <title>{messages.regionTitle}</title>
</svelte:head>

<svelte:window
  bind:innerWidth
  bind:innerHeight
  onresize={() => (dpr = window.devicePixelRatio)}
  onkeydown={handleKeydown}
  onkeyup={handleKeyup}
  onblur={() => {
    enterPress = undefined;
    hideLoupe();
  }}
  oncontextmenu={blockReloadMenu}
/>

<!-- The whole screen is the drag surface. The keyboard does the same actions (arrows, Enter, Esc). -->
<!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
<div
  class="overlay"
  class:dragging={drag !== null}
  style:cursor={dragCursor}
  role="application"
  aria-label={messages.regionTitle}
  aria-describedby="region-hint"
  tabindex="-1"
  bind:this={surface}
  onpointerdown={handlePointerDown}
  onpointermove={handlePointerMove}
  onpointerup={endDrag}
  onpointercancel={endDrag}
  onlostpointercapture={endDrag}
>
  {#if box}
    <div
      class="selection"
      style:left="{box.left}px"
      style:top="{box.top}px"
      style:width="{box.width}px"
      style:height="{box.height}px"
    >
      {#each Object.entries(handles) as [handle, cursor] (handle)}
        <div class="handle {handle}" data-handle={handle} style:cursor></div>
      {/each}
    </div>
  {:else}
    <div class="dim"></div>
  {/if}

  {#if loupeImage && box}
    <div
      class={["loupe", { left: box.left > innerWidth / 2 }]}
      style:--loupe-size="{loupeSize}px"
      aria-hidden="true"
    >
      <canvas
        width={loupePixels}
        height={loupePixels}
        {@attach (canvas) => {
          if (loupeImage) canvas.getContext("2d")?.putImageData(loupeImage, 0, 0);
        }}
      ></canvas>
    </div>
  {/if}

  <p
    class={finishError ? "visually-hidden" : "hint"}
    id="region-hint"
    style:top={hintAtBottom ? "auto" : `${hintMargin}px`}
    style:bottom={hintAtBottom ? `${hintMargin}px` : undefined}
    bind:offsetWidth={hintWidth}
    bind:offsetHeight={hintHeight}
  >
    <span class="hint-title">{selection ? messages.regionAdjustHint : messages.regionHint}</span>
    <span class="hint-keys">{messages.regionKeys}</span>
    <span class="hint-keys">{loupeStatus ? messages.regionZoomUnavailable : messages.regionZoomHint}</span>
  </p>

  <p class="visually-hidden" role="status" aria-live="polite" aria-atomic="true">
    {selectionAnnouncement}
  </p>

  {#if selection && badgePosition}
    <p
      class="badge"
      style:left="{badgePosition.left}px"
      style:top="{badgePosition.top}px"
      bind:offsetWidth={badgeWidth}
      bind:offsetHeight={badgeHeight}
    >
      {selection.width} × {selection.height}
    </p>
  {/if}

  <div
    class="toolbar"
    class:docked={!toolbarPosition}
    style:left={toolbarPosition ? `${toolbarPosition.left}px` : undefined}
    style:top={toolbarPosition ? `${toolbarPosition.top}px` : undefined}
    bind:offsetWidth={toolbarWidth}
    bind:offsetHeight={toolbarHeight}
  >
    <button type="button" class="secondary" data-region-action="cancel" aria-disabled={finished} onclick={() => void finish(null)}>{messages.cancel}</button>
    <button
      type="button"
      data-region-action="confirm"
      disabled={!selection}
      aria-disabled={selection ? finished || drag !== null : undefined}
      onclick={() => { if (selection) void finish(selection); }}
    >
      {messages.confirm}
    </button>
  </div>
  {#if finishError}
    {#key finishError}
      <p class="finish-error" role="alert" style:top={`${finishErrorTop}px`} bind:offsetHeight={finishErrorHeight}>
        {messages.regionFinishError}
      </p>
    {/key}
  {/if}
</div>

<style>
  /* The window is transparent, so paint no background and show the desktop dimmed through it */
  :global(html),
  :global(body) {
    height: 100%;
    margin: 0;
    overflow: hidden;
    background: transparent;
  }

  /* Put color-scheme here, not on :root (on the root it can make the backdrop opaque) */
  .overlay {
    --dim: rgb(8 12 18 / 50%);
    --edge: #7191ff;
    --edge-halo: rgb(14 22 42 / 85%);
    --accent: #3453c7;
    --accent-hover: #2945b5;
    --accent-pressed: #21388f;
    --accent-text: #2846b5;
    --focus: #3453c7;
    --surface: #ffffff;
    --surface-subtle: #eef0f5;
    --panel-border: #dce1e9;
    --control-border: #838b9c;
    --text: #192133;
    --text-muted: #505c70;
    --shadow: 0 8px 24px rgb(16 24 40 / 22%), 0 1px 4px rgb(16 24 40 / 16%);
    --font: "Segoe UI Variable Text", "Segoe UI", "Yu Gothic UI", Meiryo, sans-serif;
    color-scheme: light;
    position: fixed;
    inset: 0;
    overflow: hidden;
    color: var(--text);
    font-family: var(--font);
    font-size: 13px;
    line-height: 1.5;
    cursor: crosshair;
    outline: none;
    touch-action: none;
    user-select: none;
  }

  .dim {
    position: absolute;
    inset: 0;
    background: var(--dim);
  }

  /* Darken only the outside of the selection with a large shadow and show the inside as is */
  .selection {
    position: absolute;
    box-shadow:
      0 0 0 1px var(--edge),
      0 0 0 2px var(--edge-halo),
      0 0 0 100vmax var(--dim);
    cursor: move;
  }

  /* Leave the center free for moving even on very small selections. */
  .handle {
    position: absolute;
    width: min(18px, 50%);
    height: min(18px, 50%);
    transform: translate(-50%, -50%);
    display: grid;
    place-items: center;
  }

  /* Show a smaller square inside the hit area. */
  .handle::before {
    content: "";
    box-sizing: border-box;
    width: min(8px, 100%);
    height: min(8px, 100%);
    border: 1.5px solid var(--edge);
    border-radius: 2px;
    background: #ffffff;
    pointer-events: none;
  }

  .handle.nw,
  .handle.n,
  .handle.ne {
    top: 0;
  }

  .handle.e,
  .handle.w {
    top: 50%;
  }

  .handle.sw,
  .handle.s,
  .handle.se {
    top: 100%;
  }

  .handle.nw,
  .handle.w,
  .handle.sw {
    left: 0;
  }

  .handle.n,
  .handle.s {
    left: 50%;
  }

  .handle.ne,
  .handle.e,
  .handle.se {
    left: 100%;
  }

  .loupe {
    position: absolute;
    z-index: 1;
    top: 50%;
    right: 8px;
    transform: translateY(-50%);
    border: 1px solid var(--panel-border);
    border-radius: 7px;
    overflow: hidden;
    background: repeating-conic-gradient(#444 0% 25%, #30333a 0% 50%) 0 0 / 16px 16px;
    box-shadow: var(--shadow);
    pointer-events: none;
  }

  .loupe.left {
    right: auto;
    left: 8px;
  }

  .loupe canvas {
    display: block;
    width: var(--loupe-size);
    height: var(--loupe-size);
    image-rendering: crisp-edges;
    image-rendering: pixelated;
  }

  /* The center lies between the two middle rows and columns of the sample. */
  .loupe::before,
  .loupe::after {
    position: absolute;
    background: white;
    box-shadow: 0 0 0 1px #181b24;
    forced-color-adjust: none;
    content: "";
  }

  .loupe::before {
    inset: 0 auto 0 50%;
    width: 1px;
    transform: translateX(-50%);
  }

  .loupe::after {
    inset: 50% 0 auto;
    height: 1px;
    transform: translateY(-50%);
  }

  p {
    margin: 0;
  }

  .visually-hidden {
    position: absolute;
    width: 1px;
    height: 1px;
    padding: 0;
    border: 0;
    overflow: hidden;
    clip-path: inset(50%);
    white-space: nowrap;
  }

  .hint,
  .finish-error,
  .badge {
    position: absolute;
    border: 1px solid var(--panel-border);
    background: var(--surface);
    box-shadow: var(--shadow);
    pointer-events: none;
  }

  .hint,
  .finish-error {
    box-sizing: border-box;
    left: 50%;
    border-radius: 10px;
    text-align: center;
    transform: translateX(-50%);
  }

  .hint {
    max-width: calc(100% - 32px);
    padding: 9px 16px;
    display: grid;
    gap: 3px;
    overflow: hidden;
    transition: opacity 120ms ease-out;
  }

  .finish-error {
    width: max-content;
    max-width: calc(100% - 16px);
    padding: 6px 10px;
    overflow-wrap: anywhere;
  }

  .hint-title {
    font-size: 14px;
    font-weight: 600;
  }

  .hint-keys {
    color: var(--text-muted);
    font-size: 12px;
  }

  /* Keep the badge shadow small so it does not bleed onto the bright screen inside */
  .badge {
    padding: 3px 8px;
    border-radius: 6px;
    box-shadow: 0 1px 4px rgb(0 0 0 / 24%);
    font-size: 12px;
    font-weight: 600;
    font-variant-numeric: tabular-nums;
    white-space: nowrap;
  }

  .toolbar {
    position: absolute;
    padding: 4px;
    border: 1px solid var(--panel-border);
    border-radius: 10px;
    display: flex;
    gap: 4px;
    background: var(--surface);
    box-shadow: var(--shadow);
    cursor: default;
    transition: opacity 120ms ease-out;
  }

  /* With no selection, place it at the bottom center of the screen */
  .toolbar.docked {
    bottom: 32px;
    left: 50%;
    transform: translateX(-50%);
  }

  /* Hide the hint and the toolbar while dragging (hidden with opacity so focus is kept) */
  .dragging .hint,
  .dragging .toolbar {
    opacity: 0;
    pointer-events: none;
  }

  button {
    box-sizing: border-box;
    height: 32px;
    padding: 0 16px;
    border: 1px solid var(--accent);
    border-radius: 6px;
    color: white;
    background: var(--accent);
    font: 600 13px/1.5 var(--font);
    cursor: pointer;
    transition:
      background-color 120ms ease-out,
      border-color 120ms ease-out,
      color 120ms ease-out;
  }

  button:hover:not(:disabled, [aria-disabled="true"]) {
    border-color: var(--accent-hover);
    background: var(--accent-hover);
  }

  button:active:not(:disabled, [aria-disabled="true"]) {
    border-color: var(--accent-pressed);
    background: var(--accent-pressed);
  }

  button.secondary {
    border-color: var(--control-border);
    color: var(--accent-text);
    background: var(--surface);
  }

  button.secondary:hover:not(:disabled, [aria-disabled="true"]),
  button.secondary:active:not(:disabled, [aria-disabled="true"]) {
    border-color: var(--accent);
    color: var(--accent-text);
    background: var(--surface-subtle);
  }

  button:disabled,
  button[aria-disabled="true"] {
    border-color: var(--panel-border);
    color: var(--text-muted);
    background: var(--surface-subtle);
    cursor: default;
  }

  button:focus-visible {
    outline: 2px solid var(--focus);
    outline-offset: 2px;
  }

  @media (prefers-color-scheme: dark) {
    .overlay {
      --dim: rgb(0 0 0 / 55%);
      --accent: #3b5bd5;
      --accent-hover: #4765dc;
      --accent-pressed: #3651bf;
      --accent-text: #b0c0ff;
      --focus: #a8baff;
      --surface: #20242e;
      --surface-subtle: #292f3d;
      --panel-border: #393f4f;
      --control-border: #7a8499;
      --text: #f0f3fa;
      --text-muted: #b9c1d2;
      --shadow: 0 8px 24px rgb(0 0 0 / 50%), 0 1px 4px rgb(0 0 0 / 36%);
      color-scheme: dark;
    }
  }

  /* Forced colors drop box-shadow, so show the selection edge with outline */
  @media (forced-colors: active) {
    .selection {
      outline: 2px solid Highlight;
    }
  }

  @media (prefers-reduced-motion: reduce) {
    .hint,
    .toolbar,
    button {
      transition-duration: 0.01ms;
    }
  }
</style>
