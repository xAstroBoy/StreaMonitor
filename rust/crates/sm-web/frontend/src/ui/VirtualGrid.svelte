<script lang="ts" generics="T">
  // Windowed grid / list: only the rows in view (plus a few around them)
  // are in the DOM, so 10 or 10 000 items scroll the same.
  import type { Snippet } from 'svelte'

  let {
    items,
    key,
    item,
    minCol = 220,
    extra = 48,
    gap = 12,
    rowHeight = 0,
    pad = 16,
    onbottom,
  }: {
    items: T[]
    key: (it: T) => string | number
    item: Snippet<[T, number]>
    /** smallest tile width; the column count follows from it */
    minCol?: number
    /** tile height = width * 9/16 + extra */
    extra?: number
    gap?: number
    /** > 0: one column of rows this high (list mode) */
    rowHeight?: number
    pad?: number
    /** told whether the view is at the end (the log view follows the tail) */
    onbottom?: (atBottom: boolean) => void
  } = $props()

  const OVERSCAN = 2
  // null again once the view is gone, while effects may still be queued
  let scroller: HTMLDivElement | null = null
  let width = $state(0)
  let viewH = $state(0)
  let firstRow = $state(0)

  const g = $derived(rowHeight ? 0 : gap)
  const cols = $derived(rowHeight ? 1 : Math.max(1, Math.floor((width + g) / (minCol + g))))
  const colW = $derived((width - g * (cols - 1)) / cols)
  const rh = $derived(rowHeight || Math.round((colW * 9) / 16) + extra)
  const pitch = $derived(rh + g)
  const rows = $derived(Math.ceil(items.length / cols))
  const total = $derived(Math.max(0, rows * pitch - g))
  const visRows = $derived(Math.ceil(viewH / pitch) + OVERSCAN * 2)
  const start = $derived(Math.max(0, Math.min(firstRow, rows - visRows + OVERSCAN)))
  const slice = $derived(width > 0 ? items.slice(start * cols, (start + visRows) * cols) : [])

  function onScroll() {
    if (!scroller) return
    const top = scroller.scrollTop
    const r = Math.max(0, Math.floor((top - pad) / pitch) - OVERSCAN)
    if (r !== firstRow) firstRow = r
    onbottom?.(top + scroller.clientHeight >= scroller.scrollHeight - 24)
  }

  $effect(() => {
    const el = scroller
    if (!el) return
    const ro = new ResizeObserver(() => {
      const w = el.clientWidth - pad * 2
      // hidden (display:none) reports 0: keep the last layout
      if (w > 0) {
        width = w
        viewH = el.clientHeight
      }
    })
    ro.observe(el)
    return () => ro.disconnect()
  })

  // The list got shorter than the scroll position (a filter changed).
  $effect(() => {
    if (scroller && total < scroller.scrollTop) onScroll()
  })

  export function toTop() {
    if (scroller) scroller.scrollTop = 0
  }
  export function toBottom() {
    if (scroller) scroller.scrollTop = scroller.scrollHeight
  }
  /** Scrolls so that the item at `index` is in view. */
  export function reveal(index: number) {
    if (!scroller) return
    const top = Math.floor(index / cols) * pitch + pad
    if (top < scroller.scrollTop) scroller.scrollTop = top - 8
    else if (top + rh > scroller.scrollTop + scroller.clientHeight) scroller.scrollTop = top + rh - scroller.clientHeight + 8
  }
</script>

<div class="scroller" bind:this={scroller} onscroll={onScroll} style:padding="{pad}px">
  <div class="space" style:height="{total}px">
    <div
      class="win"
      style:transform="translate3d(0,{start * pitch}px,0)"
      style:grid-template-columns="repeat({cols}, minmax(0, 1fr))"
      style:grid-auto-rows="{rh}px"
      style:gap="{g}px"
    >
      {#each slice as it, i (key(it))}
        {@render item(it, start * cols + i)}
      {/each}
    </div>
  </div>
</div>

<style>
  .scroller {
    height: 100%;
    overflow-y: auto;
    overflow-x: hidden;
    overflow-anchor: none;
    contain: strict;
  }
  .space {
    position: relative;
  }
  .win {
    display: grid;
    position: absolute;
    inset: 0 0 auto 0;
    will-change: transform;
  }
</style>
