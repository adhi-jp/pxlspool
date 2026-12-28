<script lang="ts">
  import { getCurrentWindow } from "@tauri-apps/api/window";
  import { onMount, type Snippet } from "svelte";
  import Icon from "$lib/Icon.svelte";
  import type { Messages } from "$lib/i18n";

  let {
    messages,
    children,
    onsettings,
    settingsActive = false,
    settingsButton = $bindable(),
  }: {
    messages: Messages;
    children?: Snippet;
    onsettings?: (event: MouseEvent) => void;
    settingsActive?: boolean;
    settingsButton?: HTMLButtonElement;
  } = $props();

  let maximized = $state(false);

  onMount(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;

    async function updateMaximized() {
      try {
        const nextMaximized = await getCurrentWindow().isMaximized();
        if (!disposed) maximized = nextMaximized;
      } catch (error) {
        console.error(error);
      }
    }

    async function subscribe() {
      try {
        const stop = await getCurrentWindow().onResized(() => {
          void updateMaximized();
        });
        // Also unregister the listener if disposed before registration completes.
        if (disposed) {
          await stop();
        } else {
          unlisten = stop;
          void updateMaximized();
        }
      } catch (error) {
        console.error(error);
      }
    }

    async function unsubscribe() {
      try {
        await unlisten?.();
      } catch (error) {
        console.error(error);
      }
    }

    void updateMaximized();
    void subscribe();
    return () => {
      disposed = true;
      void unsubscribe();
    };
  });

  async function runWindowAction(action: "minimize" | "toggleMaximize" | "close") {
    try {
      await getCurrentWindow()[action]();
    } catch (error) {
      console.error(error);
    }
  }
</script>

<header class="titlebar" data-tauri-drag-region="deep">
  <div class="brand">
    <svg
      class="app-mark"
      viewBox="0 0 16 16"
      width="16"
      height="16"
      fill="none"
      aria-hidden="true"
      focusable="false"
    >
      <rect x="2" y="2" width="12" height="12" rx="3" stroke="currentColor" />
      <circle cx="8" cy="8" r="3" fill="currentColor" />
    </svg>
    <span>pxlspool</span>
  </div>
  <div class="caption-buttons">
    {@render children?.()}
    {#if onsettings}
      <button
        type="button"
        aria-label={messages.settings}
        title={messages.settings}
        aria-pressed={settingsActive}
        bind:this={settingsButton}
        onclick={onsettings}
      >
        <Icon name="settings" />
      </button>
    {/if}
    <button
      type="button"
      aria-label={messages.minimize}
      title={messages.minimize}
      onclick={() => void runWindowAction("minimize")}
    >
      <Icon name="minimize" />
    </button>
    <button
      type="button"
      aria-label={maximized ? messages.restore : messages.maximize}
      title={maximized ? messages.restore : messages.maximize}
      onclick={() => void runWindowAction("toggleMaximize")}
    >
      <Icon name={maximized ? "restore" : "maximize"} />
    </button>
    <button
      type="button"
      class="close"
      aria-label={messages.close}
      title={messages.close}
      onclick={() => void runWindowAction("close")}
    >
      <Icon name="close" />
    </button>
  </div>
</header>

<style>
  .titlebar {
    box-sizing: border-box;
    width: 100%;
    height: 32px;
    flex: 0 0 32px;
    display: flex;
    align-items: center;
    justify-content: space-between;
    color: var(--text);
    background: var(--canvas);
    box-shadow: inset 0 -1px var(--panel-border);
    user-select: none;
    cursor: default;
  }

  .brand {
    min-width: 0;
    padding-left: 14px;
    display: flex;
    align-items: center;
    gap: 8px;
    font-size: 13px;
    font-weight: 600;
    line-height: 1;
    white-space: nowrap;
  }

  .app-mark {
    flex: none;
    color: var(--accent-text);
  }

  .caption-buttons {
    align-self: stretch;
    flex: none;
    display: flex;
  }

  button {
    box-sizing: border-box;
    width: 46px;
    height: 32px;
    margin: 0;
    padding: 0;
    border: none;
    border-radius: 0;
    display: flex;
    align-items: center;
    justify-content: center;
    color: var(--text);
    background: transparent;
    font: inherit;
    cursor: default;
    transition:
      background-color 120ms ease-out,
      color 120ms ease-out;
  }

  button[aria-pressed="true"] {
    color: var(--accent-text);
    background: var(--accent-soft);
  }

  button:hover {
    background: color-mix(in srgb, var(--text) 8%, transparent);
  }

  button:active {
    background: color-mix(in srgb, var(--text) 14%, transparent);
  }

  button.close:hover {
    color: white;
    background: var(--danger-solid);
  }

  button.close:active {
    color: white;
    background: var(--danger-hover);
  }

  button:focus-visible {
    outline: 2px solid var(--focus);
    outline-offset: -2px;
  }

  @media (prefers-reduced-motion: reduce) {
    button {
      transition: none;
    }
  }
</style>
