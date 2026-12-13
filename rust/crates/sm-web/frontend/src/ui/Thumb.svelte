<script lang="ts" module>
  // One observer for every thumbnail on the page.
  const seen = new WeakMap<Element, (visible: boolean) => void>()
  const io = new IntersectionObserver(
    (entries) => {
      for (const e of entries) seen.get(e.target)?.(e.isIntersecting)
    },
    { rootMargin: '150px' },
  )
  const WIDTHS = [160, 320, 480, 720]
</script>

<script lang="ts">
  // Preview of one bot in a fixed 16:9 box.
  //  - nothing is requested until the box is near the viewport
  //  - the first picture comes in over a 24 px blurred copy (blur-up)
  //  - a newer frame is decoded off-screen and swapped in, so there is no
  //    flicker; the URL carries the frame version, so the browser cache
  //    answers for a frame it has seen
  //  - without a captured frame, the site's own preview image is used
  import { untrack } from 'svelte'
  import type { Bot } from '../lib/types'
  import { prefs, previewUrl } from '../lib/store.svelte'
  import { isLive } from '../lib/util'

  let { bot, width = 320, color = '#3a4360', fit = 'cover' }: { bot: Bot; width?: number; color?: string; fit?: 'cover' | 'contain' } = $props()

  let el: HTMLDivElement
  let visible = $state(false)
  let src = $state('')
  let tiny = $state('')
  let remoteFailed = $state(false)
  let shown = 0
  let shownW = 0
  let loading = false
  let lastLoad = 0
  let timer: ReturnType<typeof setTimeout> | undefined
  let dead = false

  const want = $derived.by(() => {
    const px = width * Math.min(2, window.devicePixelRatio || 1)
    return WIDTHS.find((w) => w >= px) ?? 720
  })
  const live = $derived(isLive(bot))

  $effect(() => {
    seen.set(el, (v) => (visible = v))
    io.observe(el)
    return () => {
      dead = true
      clearTimeout(timer)
      io.unobserve(el)
      seen.delete(el)
    }
  })

  $effect(() => {
    // re-run on: a new frame, coming into view, a different size
    if (visible && bot.previewVersion && want) untrack(schedule)
  })

  function schedule() {
    if (loading || dead || (bot.previewVersion === shown && shownW >= want)) return
    const wait = shown && shownW >= want ? Math.max(0, prefs.refreshSec * 1000 - (performance.now() - lastLoad)) : 0
    clearTimeout(timer)
    timer = setTimeout(load, wait)
  }

  async function load() {
    if (dead || !visible) return
    if (document.hidden) {
      timer = setTimeout(load, 1500)
      return
    }
    const v = bot.previewVersion
    const w = want
    if (!v) return
    loading = true
    const url = previewUrl(bot, w, v)
    if (!shown) tiny = previewUrl(bot, 24, v)
    const im = new Image()
    im.src = url
    try {
      await im.decode()
      if (dead) return
      src = url
      shown = v
      shownW = w
    } catch {
      // gone (bot stopped, frame dropped): keep what is shown
    }
    loading = false
    lastLoad = performance.now()
    if (visible && bot.previewVersion !== shown) schedule()
  }
</script>

<div class="thumb" bind:this={el} class:dim={!live && !bot.recording} style:--site={color}>
  {#if src}
    <img class="full" {src} alt="" draggable="false" style:object-fit={fit} />
  {:else if bot.previewVersion}
    {#if tiny}<img class="tiny" src={tiny} alt="" draggable="false" />{/if}
  {:else if bot.previewUrl && live && !remoteFailed && visible}
    <img class="full" src={bot.previewUrl} alt="" loading="lazy" decoding="async" referrerpolicy="no-referrer" draggable="false" onerror={() => (remoteFailed = true)} />
  {:else}
    <span class="letter">{bot.username.slice(0, 1).toUpperCase()}</span>
  {/if}
</div>

<style>
  .thumb {
    position: relative;
    width: 100%;
    aspect-ratio: 16 / 9;
    overflow: hidden;
    background:
      radial-gradient(120% 90% at 20% 0%, color-mix(in srgb, var(--site) 34%, transparent), transparent 70%),
      linear-gradient(160deg, var(--thumb-a), var(--thumb-b));
    display: grid;
    place-items: center;
    contain: strict;
  }
  img {
    position: absolute;
    inset: 0;
    width: 100%;
    height: 100%;
    object-fit: cover;
    user-select: none;
  }
  .full {
    animation: in 0.25s ease-out;
  }
  .tiny {
    filter: blur(12px);
    transform: scale(1.15);
  }
  .dim img {
    filter: grayscale(0.85) brightness(0.55);
  }
  .letter {
    font-size: clamp(18px, 26cqw, 44px);
    font-weight: 700;
    color: color-mix(in srgb, var(--site) 60%, #ffffff 10%);
    opacity: 0.55;
  }
  @keyframes in {
    from {
      opacity: 0;
    }
  }
</style>
