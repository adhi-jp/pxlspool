<script lang="ts">
  import { invoke } from "@tauri-apps/api/core";
  import { onDestroy, onMount } from "svelte";
  import { catalogs, resolveLocale } from "$lib/i18n";
  import { blockReloadMenu, isReloadKey } from "$lib/reload";

  // The selection is in physical pixels from this screen (= monitor) top-left. Width and height are even.
  type Rect = { x: number; y: number; width: number; height: number };
  type Point = { x: number; y: number };
  type Drag = { pointerId: number; mode: string; start: Point; origin: Rect | null };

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
  const query = new URLSearchParams(location.search);
  const locale = resolveLocale(query.get("lang"));
  const messages = catalogs[locale];

  let innerWidth = $state(window.innerWidth);
  let innerHeight = $state(window.innerHeight);
  let dpr = $state(window.devicePixelRatio);
  let selection = $state.raw<Rect | null>(null);
  let selectionAnnouncement = $state(messages.regionEmptyAnnouncement);
  let drag = $state.raw<Drag | null>(null);
  // The pointer capture makes the overlay choose the cursor during a drag.
  let dragCursor = $derived(drag && (drag.mode === "move" ? "move" : handles[drag.mode]));
  let surface = $state<HTMLElement>();
  let badgeWidth = $state(0);
  let badgeHeight = $state(0);
  let toolbarWidth = $state(0);
  let toolbarHeight = $state(0);
  let finished = false;
  let announceTimer: ReturnType<typeof setTimeout> | undefined;

  // The selection is limited to the physical pixel dimensions of the monitor, passed as width/height on open.
  // With a fractional scale factor, conversion from CSS px can be off by 1 pixel, so use them when passed.
  const boundsWidth = dimension(query.get("width"));
  const boundsHeight = dimension(query.get("height"));
  let maxX = $derived(boundsWidth ?? Math.round(innerWidth * dpr));
  let maxY = $derived(boundsHeight ?? Math.round(innerHeight * dpr));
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
    if (
      left < toolbarPosition.left + toolbarWidth + gap &&
      left + badgeWidth + gap > toolbarPosition.left &&
      top < toolbarBottom + gap &&
      top + badgeHeight + gap > toolbarPosition.top
    ) {
      const aboveToolbar = toolbarPosition.top - gap - badgeHeight;
      top = clamp(aboveToolbar >= margin ? aboveToolbar : toolbarBottom + gap, margin, maxTop);
    }
    return { left, top };
  });

  // Focus the drag surface for screen readers. Key input is handled for the whole window, so
  // keys work right after opening even if focus from before showing does not carry over.
  onMount(() => {
    document.documentElement.lang = locale;
    surface?.focus();
  });
  onDestroy(() => clearTimeout(announceTimer));

  function dimension(value: string | null) {
    const parsed = Number(value);
    return value && Number.isInteger(parsed) && parsed > 0 ? parsed : undefined;
  }

  function clamp(value: number, min: number, max: number) {
    return Math.min(Math.max(value, min), max);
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

  function resized(origin: Rect, handle: string, dx: number, dy: number): Rect {
    let { x, y, width, height } = origin;
    const right = x + width;
    const bottom = y + height;
    if (handle.includes("w")) {
      width = even(right - clamp(x + dx, 0, right - 2));
      x = right - width;
    }
    if (handle.includes("e")) width = even(clamp(right + dx, x + 2, maxX) - x);
    if (handle.includes("n")) {
      height = even(bottom - clamp(y + dy, 0, bottom - 2));
      y = bottom - height;
    }
    if (handle.includes("s")) height = even(clamp(bottom + dy, y + 2, maxY) - y);
    return { x, y, width, height };
  }

  function finish(region: Rect | null) {
    if (finished) return;
    finished = true;
    // On failure, allow confirming or canceling again.
    invoke("finish_region_select", { region }).catch((error) => {
      finished = false;
      console.error(error);
    });
  }

  function handlePointerDown(event: PointerEvent) {
    const target = event.target as Element;
    if (drag || event.button !== 0 || target.closest(".toolbar")) return;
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
      const [x, width] = span(clamp(start.x, 0, maxX), clamp(point.x, 0, maxX));
      const [y, height] = span(clamp(start.y, 0, maxY), clamp(point.y, 0, maxY));
      selection = width >= 2 && height >= 2 ? { x, y, width, height } : null;
    } else if (origin && mode === "move") {
      selection = {
        ...origin,
        x: clamp(origin.x + dx, 0, maxX - origin.width),
        y: clamp(origin.y + dy, 0, maxY - origin.height),
      };
    } else if (origin) {
      selection = resized(origin, mode, dx, dy);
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

  function handleKeyup(event: KeyboardEvent) {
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
    if (event.key === "Escape") {
      event.preventDefault();
      finish(null);
      return;
    }
    // Leave Enter on a button to the button itself.
    if (event.key === "Enter" && !(event.target instanceof HTMLButtonElement)) {
      event.preventDefault();
      if (selection) finish(selection);
      return;
    }
    const arrow = arrows[event.key];
    if (!arrow) return;
    event.preventDefault();
    // With no selection, the first arrow key makes a centered region of half the width and height (keyboard-only selection).
    if (!selection) {
      const width = Math.max(2, even(maxX / 2));
      const height = Math.max(2, even(maxY / 2));
      selection = {
        x: Math.floor((maxX - width) / 2),
        y: Math.floor((maxY - height) / 2),
        width,
        height,
      };
      announceSoon();
      return;
    }
    const { x, y, width, height } = selection;
    if (event.ctrlKey) {
      // Ctrl+arrow resizes the right and bottom edges in even steps.
      const step = event.shiftKey ? 20 : 2;
      selection = {
        x,
        y,
        width: clamp(width + arrow.x * step, 2, even(maxX - x)),
        height: clamp(height + arrow.y * step, 2, even(maxY - y)),
      };
    } else {
      const step = event.shiftKey ? 10 : 1;
      selection = {
        x: clamp(x + arrow.x * step, 0, maxX - width),
        y: clamp(y + arrow.y * step, 0, maxY - height),
        width,
        height,
      };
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

  <p class="hint" id="region-hint">
    <span class="hint-title">{messages.regionHint}</span>
    <span class="hint-keys">{messages.regionKeys}</span>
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
    <button type="button" class="secondary" onclick={() => finish(null)}>{messages.cancel}</button>
    <button type="button" disabled={!selection} onclick={() => selection && finish(selection)}>
      {messages.confirm}
    </button>
  </div>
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

  .handle {
    position: absolute;
    box-sizing: border-box;
    width: 8px;
    height: 8px;
    border: 1.5px solid var(--edge);
    border-radius: 2px;
    background: #ffffff;
    transform: translate(-50%, -50%);
  }

  /* Give a hit area larger than the visible size for easier grabbing */
  .handle::before {
    position: absolute;
    inset: -5px;
    content: "";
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
  .badge {
    position: absolute;
    border: 1px solid var(--panel-border);
    background: var(--surface);
    box-shadow: var(--shadow);
    pointer-events: none;
  }

  .hint {
    box-sizing: border-box;
    top: 24px;
    left: 50%;
    max-width: calc(100% - 32px);
    padding: 9px 16px;
    border-radius: 10px;
    display: grid;
    gap: 3px;
    overflow: hidden;
    text-align: center;
    white-space: normal;
    transform: translateX(-50%);
    transition: opacity 120ms ease-out;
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

  button:hover:not(:disabled) {
    border-color: var(--accent-hover);
    background: var(--accent-hover);
  }

  button:active:not(:disabled) {
    border-color: var(--accent-pressed);
    background: var(--accent-pressed);
  }

  button.secondary {
    border-color: var(--control-border);
    color: var(--accent-text);
    background: var(--surface);
  }

  button.secondary:hover:not(:disabled),
  button.secondary:active:not(:disabled) {
    border-color: var(--accent);
    color: var(--accent-text);
    background: var(--surface-subtle);
  }

  button:disabled {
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
