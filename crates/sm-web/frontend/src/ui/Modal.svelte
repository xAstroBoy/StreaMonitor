<script lang="ts" module>
  // How many dialogs are open; the global shortcuts stay quiet meanwhile.
  export const modals = $state({ open: 0 })
</script>

<script lang="ts">
  import { onMount, type Snippet } from 'svelte'
  import Icon from './Icon.svelte'

  let {
    title,
    onclose,
    wide = false,
    side = false,
    children,
    footer,
  }: { title: string; onclose: () => void; wide?: boolean; side?: boolean; children: Snippet; footer?: Snippet } = $props()

  let panel: HTMLDivElement

  // onMount, not $effect: the counter is written here, and an effect
  // that reads what it writes would run again.
  onMount(() => {
    modals.open++
    const prev = document.activeElement as HTMLElement | null
    const first = panel.querySelector<HTMLElement>('[autofocus], input, select, textarea, button.primary')
    ;(first ?? panel).focus()
    return () => {
      modals.open--
      if (prev && prev !== document.body && prev.isConnected) prev.focus()
      else (document.activeElement as HTMLElement | null)?.blur?.()
    }
  })

  function key(e: KeyboardEvent) {
    if (e.key === 'Escape') {
      e.stopPropagation()
      onclose()
    }
  }
</script>

<!-- svelte-ignore a11y_no_static_element_interactions -->
<div class="backdrop" class:side onmousedown={(e) => e.target === e.currentTarget && onclose()} onkeydown={key}>
  <div class="panel" class:wide class:side bind:this={panel} tabindex="-1" role="dialog" aria-modal="true" aria-label={title}>
    <header>
      <h2>{title}</h2>
      <button class="icon" onclick={onclose} aria-label="Close"><Icon name="x" /></button>
    </header>
    <div class="body">{@render children()}</div>
    {#if footer}<footer>{@render footer()}</footer>{/if}
  </div>
</div>

<style>
  .backdrop {
    position: fixed;
    inset: 0;
    z-index: 50;
    background: rgb(4 6 10 / 0.62);
    display: grid;
    place-items: center;
    padding: 16px;
    animation: fade 0.12s ease-out;
  }
  .backdrop.side {
    place-items: stretch end;
    padding: 0;
  }
  .panel {
    width: min(460px, 100%);
    max-height: min(92dvh, 900px);
    display: flex;
    flex-direction: column;
    background: var(--bg-2);
    border: 1px solid var(--line);
    border-radius: 14px;
    box-shadow: 0 24px 60px rgb(0 0 0 / 0.5);
    animation: pop 0.14s ease-out;
  }
  .panel.wide {
    width: min(760px, 100%);
  }
  .panel.side {
    width: min(520px, 100%);
    max-height: none;
    height: 100dvh;
    border-radius: 0;
    border-width: 0 0 0 1px;
    animation: slide 0.16s ease-out;
  }
  header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 14px 16px;
    border-bottom: 1px solid var(--line);
  }
  h2 {
    margin: 0;
    font-size: 15px;
    font-weight: 600;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .body {
    padding: 16px;
    overflow: auto;
    flex: 1;
  }
  footer {
    display: flex;
    justify-content: flex-end;
    gap: 8px;
    flex-wrap: wrap;
    padding: 12px 16px;
    border-top: 1px solid var(--line);
  }
  @keyframes fade {
    from {
      opacity: 0;
    }
  }
  @keyframes pop {
    from {
      opacity: 0;
      transform: translateY(6px) scale(0.985);
    }
  }
  @keyframes slide {
    from {
      transform: translateX(24px);
      opacity: 0;
    }
  }
</style>
