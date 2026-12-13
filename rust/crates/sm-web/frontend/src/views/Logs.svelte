<script lang="ts" module>
  const ui = $state({ level: 'info', search: '', follow: true })
  const ORDER: Record<string, number> = { trace: 0, debug: 1, info: 2, warn: 3, warning: 3, error: 4, err: 4, critical: 5 }
</script>

<script lang="ts">
  import { tick } from 'svelte'
  import type { LogLine } from '../lib/types'
  import { app, logs } from '../lib/store.svelte'
  import { clock } from '../lib/util'
  import VirtualGrid from '../ui/VirtualGrid.svelte'
  import Icon from '../ui/Icon.svelte'

  let grid = $state<{ toBottom(): void }>()
  let expanded = $state<LogLine | null>(null)

  const shown = $derived.by(() => {
    app.logRev
    const min = ORDER[ui.level] ?? 0
    const q = ui.search.trim().toLowerCase()
    return logs.filter((l) => (ORDER[l.level.toLowerCase()] ?? 2) >= min && (!q || l.message.toLowerCase().includes(q) || l.target.toLowerCase().includes(q)))
  })

  // New lines keep the view at the end while "follow" is on.
  $effect(() => {
    shown.length
    if (ui.follow) tick().then(() => grid?.toBottom())
  })

  const cls = (level: string) => {
    const o = ORDER[level.toLowerCase()] ?? 2
    return o >= 4 ? 'e' : o === 3 ? 'w' : o <= 1 ? 'd' : 'i'
  }

  function copy() {
    navigator.clipboard?.writeText(shown.map((l) => `${clock(l.ts_ms)} ${l.level.toUpperCase()} ${l.target} ${l.message}`).join('\n'))
  }
</script>

<div class="logs">
  <div class="bar row wrap">
    <h1>Logs</h1>
    <span class="muted">{shown.length}</span>
    <span class="grow"></span>
    <input class="search" type="search" placeholder="Filter text" bind:value={ui.search} />
    <select class="auto" bind:value={ui.level} aria-label="Minimum level">
      <option value="debug">Debug and up</option>
      <option value="info">Info and up</option>
      <option value="warn">Warnings and errors</option>
      <option value="error">Errors only</option>
    </select>
    <button class="small" class:on={ui.follow} onclick={() => ((ui.follow = !ui.follow), ui.follow && grid?.toBottom())} title="Stay at the newest line">
      <Icon name="down" size={14} /> Follow
    </button>
    <button class="small" onclick={copy}>Copy</button>
  </div>
  <div class="out mono">
    {#if !shown.length}
      <div class="empty">No log lines{logs.length ? ' at this level' : ' yet'}.</div>
    {:else}
      <VirtualGrid bind:this={grid} items={shown} key={(l) => l.n} rowHeight={22} pad={0} onbottom={(b) => (ui.follow = b)}>
        {#snippet item(l: LogLine)}
          <!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_static_element_interactions -->
          <div class="l {cls(l.level)}" onclick={() => (expanded = expanded === l ? null : l)}>
            <span class="t">{clock(l.ts_ms)}</span>
            <span class="lv">{l.level.slice(0, 4).toUpperCase()}</span>
            <span class="tg ell">{l.target}</span>
            <span class="m ell">{l.message}</span>
          </div>
        {/snippet}
      </VirtualGrid>
    {/if}
  </div>
  {#if expanded}
    <!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_static_element_interactions -->
    <div class="full mono" onclick={() => (expanded = null)}>
      <span class="muted">{new Date(expanded.ts_ms).toLocaleString()} · {expanded.level} · {expanded.target}</span>
      <div>{expanded.message}</div>
    </div>
  {/if}
</div>

<style>
  .logs {
    height: 100%;
    display: flex;
    flex-direction: column;
  }
  .bar {
    padding: 12px 16px;
  }
  h1 {
    font-size: 18px;
  }
  .search {
    max-width: 260px;
  }
  .auto {
    width: auto;
  }
  .out {
    flex: 1;
    min-height: 0;
    border-top: 1px solid var(--line);
    background: var(--log-bg);
  }
  .l {
    display: grid;
    grid-template-columns: 62px 40px 90px minmax(0, 1fr);
    gap: 10px;
    padding: 0 16px;
    line-height: 22px;
    white-space: nowrap;
    cursor: default;
    contain: strict;
  }
  .l:hover {
    background: var(--row-hover);
  }
  .t,
  .tg {
    color: var(--faint);
  }
  .lv {
    font-weight: 700;
    color: var(--muted);
  }
  .e .lv,
  .e .m {
    color: var(--log-err);
  }
  .w .lv,
  .w .m {
    color: var(--log-warn);
  }
  .d .m {
    color: var(--muted);
  }
  .full {
    padding: 10px 16px;
    border-top: 1px solid var(--line);
    background: var(--bg-2);
    white-space: pre-wrap;
    word-break: break-word;
    max-height: 30vh;
    overflow: auto;
  }
  @media (max-width: 640px) {
    .l {
      grid-template-columns: 62px 40px minmax(0, 1fr);
    }
    .tg {
      display: none;
    }
  }
</style>
