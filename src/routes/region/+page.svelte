<script lang="ts">
  import { invoke } from "@tauri-apps/api/core";
  import { onMount } from "svelte";
  import { catalogs, resolveLocale } from "$lib/i18n";

  // The selection is in physical pixels from this screen (= monitor) top-left. Width and height are even.
  type Rect = { x: number; y: number; width: number; height: number };
  type Point = { x: number; y: number };
  type Drag = { pointerId: number; mode: string; start: Point; origin: Rect | null };

  // 8 handles. Each moves the edges for the directions (n/s/e/w) in its name.
  const handles = ["nw", "n", "ne", "e", "se", "s", "sw", "w"];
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
  let surface = $state<HTMLElement>();
  let badgeWidth = $state(0);
  let badgeHeight = $state(0);
  let toolbarWidth = $state(0);
  let toolbarHeight = $state(0);
  let finished = false;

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
  // The badge goes outside the selection top-left; inside if there is no room above or the toolbar is above.
  let badgePosition = $derived.by(() => {
    if (!box) return undefined;
    const above = box.top - gap - badgeHeight;
    return {
      left: clamp(box.left, margin, innerWidth - badgeWidth - margin),
      top: above >= margin && !toolbarAbove ? above : box.top + gap,
    };
  });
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

  // Focus the drag surface for screen readers. Key input is handled for the whole window, so
  // keys work right after opening even if focus from before showing does not carry over.
  onMount(() => {
    document.documentElement.lang = locale;
    surface?.focus();
  });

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
    selectionAnnouncement = selection
      ? messages.regionAnnouncement(selection)
      : messages.regionEmptyAnnouncement;
  }

  function endDrag(event: PointerEvent) {
    if (drag?.pointerId !== event.pointerId) return;
    announceSelection();
    drag = null;
  }

  function handleKeydown(event: KeyboardEvent) {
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
      announceSelection();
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
    announceSelection();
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
/>

<!-- The whole screen is the drag surface. The keyboard does the same actions (arrows, Enter, Esc). -->
<!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
<div
  class="overlay"
  class:dragging={drag !== null}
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
      {#each handles as handle (handle)}
        <div class="handle {handle}" data-handle={handle}></div>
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
    --edge: #0f6cbd;
    --accent: #0f6cbd;
    --accent-hover: #115ea3;
    --accent-pressed: #0c3b5e;
    --accent-text: #0f6cbd;
    --focus: #005fb8;
    --surface: #ffffff;
    --surface-subtle: #f8fafc;
    --panel-border: #d7dde5;
    --control-border: #808a99;
    --text: #18202b;
    --text-muted: #566274;
    --shadow: 0 12px 32px rgb(16 24 40 / 22%), 0 2px 8px rgb(16 24 40 / 14%);
    color-scheme: light;
    position: fixed;
    inset: 0;
    overflow: hidden;
    color: var(--text);
    font-family: "Yu Gothic UI", "Segoe UI", Meiryo, sans-serif;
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

  .handle.nw,
  .handle.se {
    cursor: nwse-resize;
  }

  .handle.ne,
  .handle.sw {
    cursor: nesw-resize;
  }

  .handle.n,
  .handle.s {
    cursor: ns-resize;
  }

  .handle.e,
  .handle.w {
    cursor: ew-resize;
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
    border: 1px solid color-mix(in srgb, var(--panel-border) 70%, transparent);
    border-radius: 999px;
    background: color-mix(in srgb, var(--surface) 88%, transparent);
    box-shadow: var(--shadow);
    backdrop-filter: blur(12px);
    pointer-events: none;
    white-space: nowrap;
  }

  .hint {
    box-sizing: border-box;
    top: 24px;
    left: 50%;
    max-width: calc(100% - 32px);
    padding: 8px 16px;
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: center;
    gap: 4px 12px;
    overflow: hidden;
    text-align: center;
    white-space: normal;
    transform: translateX(-50%);
    transition: opacity 120ms ease-out;
  }

  .hint-title {
    font-weight: 600;
  }

  .hint-keys {
    color: var(--text-muted);
  }

  /* Keep the badge shadow small so it does not bleed onto the bright screen inside */
  .badge {
    padding: 2px 10px;
    box-shadow: 0 1px 4px rgb(0 0 0 / 24%);
    font-size: 12px;
    font-weight: 600;
    font-variant-numeric: tabular-nums;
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
    font: 600 13px/1.5 "Yu Gothic UI", "Segoe UI", Meiryo, sans-serif;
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
      --edge: #60a5fa;
      --accent-text: #60a5fa;
      --focus: #60a5fa;
      --surface: #202327;
      --surface-subtle: #282c31;
      --panel-border: #3d434c;
      --control-border: #6f7884;
      --text: #f3f5f7;
      --text-muted: #b6bec9;
      --shadow: 0 14px 36px rgb(0 0 0 / 52%), 0 2px 10px rgb(0 0 0 / 36%);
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
