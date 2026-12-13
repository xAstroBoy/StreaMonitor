<script lang="ts">
  import type { Bot } from '../lib/types'
  import { time } from '../lib/store.svelte'
  import { ago, bytes, duration, tone } from '../lib/util'
  import Thumb from './Thumb.svelte'
  import Icon from './Icon.svelte'

  let {
    bot,
    color,
    width,
    selected,
    selecting,
    focused = false,
    onopen,
    onselect,
    ontoggle,
  }: {
    bot: Bot
    color: string
    width: number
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
<div class="tile" class:sel={selected} class:focused class:rec={bot.recording} onclick={click}>
  <Thumb {bot} {width} {color} />
  <div class="top">
    <span class="site" style:background={color}>{bot.siteSlug}</span>
    {#if bot.recording}
      <span class="pill solid t-rec"><span class="dot pulse"></span>{duration(bot.recordingStats.durationSec)}</span>
    {:else}
      <span class="pill badge t-{t}">{bot.statusText}</span>
    {/if}
  </div>
  <button class="chk" class:show={selecting || selected} aria-label="Select" onclick={(e) => (e.stopPropagation(), onselect(bot, e))}>
    {#if selected}<Icon name="check" size={14} />{/if}
  </button>
  <div class="quick">
    <button class="q" title={bot.running ? 'Stop' : 'Start'} onclick={(e) => (e.stopPropagation(), ontoggle(bot))}>
      <Icon name={bot.running ? 'stop' : 'play'} size={14} />
    </button>
  </div>
  <div class="meta">
    <div class="name ell" title={bot.username}>{bot.username}</div>
    <div class="sub ell">
      {#if bot.recording}
        {bytes(bot.recordingStats.bytesWritten)}{#if bot.recordingStats.recordingHeight}
          · {bot.recordingStats.recordingHeight}p{/if}
      {:else}
        {ago(bot.lastStatusChangeMs, time.now)}{#if bot.fileCount}
          · {bot.fileCount} files{/if}
      {/if}
      {#if bot.groupName}· <span title="Group">{bot.groupName}</span>{/if}
    </div>
  </div>
</div>

<style>
  .tile {
    position: relative;
    border-radius: var(--radius);
    overflow: hidden;
    background: var(--bg-2);
    border: 1px solid var(--line);
    cursor: pointer;
    contain: layout paint;
    user-select: none;
  }
  .tile:hover {
    border-color: var(--line-2);
  }
  .tile.rec {
    border-color: #ff4d5e55;
  }
  .tile.sel {
    border-color: var(--accent);
    box-shadow: 0 0 0 1px var(--accent);
  }
  .tile.focused {
    outline: 2px solid var(--accent);
    outline-offset: 1px;
  }
  .top {
    position: absolute;
    top: 6px;
    left: 6px;
    right: 6px;
    display: flex;
    justify-content: space-between;
    gap: 6px;
    pointer-events: none;
  }
  .site {
    height: 20px;
    padding: 0 6px;
    border-radius: 6px;
    font-size: 11px;
    font-weight: 700;
    line-height: 20px;
    color: #fff;
    text-shadow: 0 1px 1px rgb(0 0 0 / 0.4);
  }
  .badge {
    background: rgb(8 10 16 / 0.72);
    backdrop-filter: none;
  }
  .chk {
    position: absolute;
    left: 6px;
    top: 32px;
    width: 22px;
    height: 22px;
    padding: 0;
    border-radius: 6px;
    background: rgb(8 10 16 / 0.72);
    border: 1.5px solid #ffffff66;
    color: #0b1020;
    opacity: 0;
  }
  .sel .chk {
    background: var(--accent);
    border-color: var(--accent);
  }
  .quick {
    position: absolute;
    right: 6px;
    bottom: 54px;
    opacity: 0;
  }
  .q {
    width: 28px;
    height: 28px;
    padding: 0;
    border-radius: 50%;
    background: rgb(8 10 16 / 0.8);
    border-color: #ffffff33;
  }
  .tile:hover .chk,
  .tile:hover .quick,
  .chk.show {
    opacity: 1;
  }
  .meta {
    padding: 7px 10px 8px;
    height: 48px;
  }
  .name {
    font-weight: 600;
    font-size: 13.5px;
  }
  .sub {
    font-size: 12px;
    color: var(--muted);
  }
  @media (hover: none) {
    .quick {
      display: none;
    }
  }
</style>
