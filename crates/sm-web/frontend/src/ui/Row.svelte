<script lang="ts">
  import type { Bot } from '../lib/types'
  import { time } from '../lib/store.svelte'
  import { ago, bytes, duration, tone } from '../lib/util'
  import Thumb from './Thumb.svelte'
  import Icon from './Icon.svelte'

  let {
    bot,
    color,
    selected,
    selecting,
    focused = false,
    onopen,
    onselect,
    ontoggle,
  }: {
    bot: Bot
    color: string
    selected: boolean
    selecting: boolean
    focused?: boolean
    onopen: (b: Bot) => void
    onselect: (b: Bot, e: MouseEvent) => void
    ontoggle: (b: Bot) => void
  } = $props()

  const t = $derived(tone(bot))

  function click(e: MouseEvent) {
    if (selecting || e.ctrlKey || e.metaKey || e.shiftKey) onselect(bot, e)
    else onopen(bot)
  }
</script>

<!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_static_element_interactions -->
<div class="r" class:sel={selected} class:focused onclick={click}>
  <button class="chk" class:on={selected} aria-label="Select" onclick={(e) => (e.stopPropagation(), onselect(bot, e))}>
    {#if selected}<Icon name="check" size={13} />{/if}
  </button>
  <div class="th"><Thumb {bot} width={80} {color} /></div>
  <div class="who">
    <div class="name ell">{bot.username}</div>
    <div class="site ell"><span class="sw" style:background={color}></span>{bot.siteName}{#if bot.groupName} · {bot.groupName}{/if}</div>
  </div>
  <div class="st">
    {#if bot.recording}
      <span class="pill solid t-rec"><span class="dot pulse"></span>REC {duration(bot.recordingStats.durationSec)}</span>
    {:else}
      <span class="pill t-{t}">{bot.statusText}</span>
    {/if}
  </div>
  <div class="c since muted">{ago(bot.lastStatusChangeMs, time.now)}</div>
  <div class="c now muted ell">
    {#if bot.recording}
      {bytes(bot.recordingStats.bytesWritten)} · {bot.recordingStats.currentSpeed.toFixed(2)}x{#if bot.recordingStats.recordingHeight}
        · {bot.recordingStats.recordingHeight}p{/if}
    {:else if bot.lastError}
      <span class="t-err" style:color="var(--err)" title={bot.lastError}>{bot.lastError}</span>
    {/if}
  </div>
  <div class="c tot muted">{bot.fileCount} · {bytes(bot.totalBytes)}</div>
  <div class="acts">
    <button class="icon" title={bot.running ? 'Stop' : 'Start'} onclick={(e) => (e.stopPropagation(), ontoggle(bot))}>
      <Icon name={bot.running ? 'stop' : 'play'} size={15} />
    </button>
  </div>
</div>

<style>
  .r {
    display: grid;
    grid-template-columns: 22px 80px minmax(120px, 1.4fr) 150px 70px minmax(0, 1.2fr) 130px 34px;
    align-items: center;
    gap: 12px;
    padding: 0 10px;
    border-bottom: 1px solid var(--line);
    cursor: pointer;
    user-select: none;
    contain: strict;
    font-size: 13px;
  }
  .r:hover {
    background: var(--row-hover);
  }
  .r.sel {
    background: var(--accent-bg);
  }
  .r.focused {
    box-shadow: inset 2px 0 0 var(--accent);
  }
  .chk {
    width: 20px;
    height: 20px;
    padding: 0;
    border-radius: 5px;
    background: transparent;
    border: 1.5px solid var(--line-2);
    color: var(--on-accent);
  }
  .chk.on {
    background: var(--accent);
    border-color: var(--accent);
  }
  .th {
    width: 80px;
    border-radius: 5px;
    overflow: hidden;
  }
  .name {
    font-weight: 600;
  }
  .site {
    font-size: 12px;
    color: var(--muted);
  }
  .sw {
    display: inline-block;
    width: 8px;
    height: 8px;
    border-radius: 2px;
    margin-right: 6px;
  }
  .tot {
    text-align: right;
    white-space: nowrap;
  }
  @container (max-width: 900px) {
    .r {
      grid-template-columns: 22px 80px minmax(0, 1fr) auto 34px;
    }
    .c {
      display: none;
    }
  }
  @container (max-width: 520px) {
    .r {
      grid-template-columns: 22px 64px minmax(0, 1fr) auto;
      gap: 8px;
    }
    .th {
      width: 64px;
    }
    .acts {
      display: none;
    }
  }
</style>
