<script lang="ts">
  import { icons, type IconName } from "$lib/icons";

  let { name, class: className }: { name: IconName; class?: string } = $props();
</script>

<svg
  class={className}
  viewBox="0 0 16 16"
  width="16"
  height="16"
  fill="currentColor"
  aria-hidden="true"
  focusable="false"
>
  <path d={icons[name]} />
</svg>
