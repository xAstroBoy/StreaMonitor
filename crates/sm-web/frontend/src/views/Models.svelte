<script lang="ts" module>
  // Kept while the view is not shown, so coming back restores the search.
  const ui = $state({ search: '' })
</script>

<script lang="ts">
  import type { Bot } from '../lib/types'
  import { S } from '../lib/types'
  import { act, app, bots, modelPath, prefs, savePrefs, toast } from '../lib/store.svelte'
  import { cmp, isError, isLive, rank, siteColor } from '../lib/util'
  import { modals } from '../ui/Modal.svelte'
  import Icon from '../ui/Icon.svelte'
  import VirtualGrid from '../ui/VirtualGrid.svelte'
  import Tile from '../ui/Tile.svelte'
  import Row from '../ui/Row.svelte'
  import Detail from './Detail.svelte'
  import ModelDialog from './ModelDialog.svelte'

  let grid = $state<{ toTop(): void; reveal(i: number): void }>()
  let searchEl: HTMLInputElement
  let sel = $state.raw(new Set<string>())
  let anchor = -1
  let cursor = $state(-1)
  let openId = $state<string | null>(null)
  let dialog = $state<null | { edit?: Bot }>(null)
  let menu = $state(false)
  let busy = $state(false)

  const FILTERS: [string, string, (b: Bot) => boolean][] = [
    ['all', 'All', () => true],
    ['rec', 'Recording', (b) => b.recording],
    ['live', 'Live', isLive],
    ['private', 'Private', (b) => b.status === S.Private || b.status === S.Restricted],
    ['off', 'Offline', (b) => b.status === S.Offline || b.status === S.LongOffline],
    ['paused', 'Paused', (b) => !b.running],
    ['err', 'Errors', isError],
  ]

  const SORTS: Record<string, [string, (a: Bot, b: Bot) => number]> = {
    smart: ['Activity', (a, b) => rank(a) - rank(b) || cmp(a.username.toLowerCase(), b.username.toLowerCase())],
    name: ['Name', (a, b) => cmp(a.username.toLowerCase(), b.username.toLowerCase())],
    site: ['Site', (a, b) => cmp(a.siteSlug, b.siteSlug) || cmp(a.username.toLowerCase(), b.username.toLowerCase())],
    recent: ['Last change', (a, b) => b.lastStatusChangeMs - a.lastStatusChangeMs],
    size: ['Size on disk', (a, b) => b.totalBytes - a.totalBytes],
    files: ['File count', (a, b) => b.fileCount - a.fileCount],
  }

  const all = $derived.by(() => {
    app.rev
    return [...bots.values()]
  })

  const siteScoped = $derived(prefs.site ? all.filter((b) => b.siteSlug === prefs.site) : all)

  const counts = $derived.by(() => {
    const c: Record<string, number> = {}
    for (const [id, , test] of FILTERS) {
      let n = 0
      for (const b of siteScoped) if (test(b)) n++
      c[id] = n
    }
    return c
  })

  const siteCounts = $derived.by(() => {
    const c = new Map<string, number>()
    for (const b of all) c.set(b.siteSlug, (c.get(b.siteSlug) ?? 0) + 1)
    return c
  })

  const list = $derived.by(() => {
    const test = (FILTERS.find((f) => f[0] === prefs.status) ?? FILTERS[0])[2]
    const words = ui.search.toLowerCase().split(/\s+/).filter(Boolean)
    const out = siteScoped.filter((b) => {
      if (!test(b)) return false
      if (!words.length) return true
      const hay = `${b.username} ${b.siteSlug} ${b.siteName} ${b.groupName} ${b.country}`.toLowerCase()
      return words.every((w) => hay.includes(w))
    })
    return out.sort((SORTS[prefs.sort] ?? SORTS.smart)[1])
  })

  const colors = $derived(new Map(app.sites.map((s) => [s.slug, siteColor(app.sites, s.slug)])))
  const colorOf = (slug: string) => colors.get(slug) ?? siteColor(app.sites, slug)
  const selected = $derived.by(() => {
    app.rev
    return [...sel].map((id) => bots.get(id)).filter(Boolean) as Bot[]
  })
  const opened = $derived.by(() => {
    app.rev
    return openId ? (bots.get(openId) ?? null) : null
  })

  function setPref<K extends keyof typeof prefs>(k: K, v: (typeof prefs)[K]) {
    prefs[k] = v
    savePrefs()
    grid?.toTop()
  }

  function select(b: Bot, e: MouseEvent) {
    const i = list.indexOf(b)
    const next = new Set(sel)
    if (e.shiftKey && anchor >= 0) {
      const [a, z] = i < anchor ? [i, anchor] : [anchor, i]
      for (let k = a; k <= z; k++) next.add(list[k].id)
    } else {
      if (next.has(b.id)) next.delete(b.id)
      else next.add(b.id)
      anchor = i
    }
    sel = next
  }

  const toggle = (b: Bot) => act(`${modelPath(b)}/${b.running ? 'stop' : 'start'}`, 'POST', undefined, `${b.username}: ${b.running ? 'stopped' : 'started'}`)

  async function bulk(action: string, extra: Record<string, unknown> = {}) {
    const items = selected.map((b) => ({ username: b.username, site: b.siteSlug }))
    if (!items.length) return
    if (action === 'remove' && !confirm(`Remove ${items.length} model(s) from the list? Recorded files stay on disk.`)) return
    busy = true
    const r = await act('/models/bulk', 'POST', { action, items, ...extra })
    busy = false
    if (r?.errors?.length) toast(r.errors.slice(0, 3).map((e: any) => `${e.model}: ${e.error}`).join('\n'), 'err', 7000)
    if (action === 'remove') sel = new Set()
  }

  async function global(path: string, question: string) {
    menu = false
    if (confirm(question)) await act(path)
  }

  function onkey(e: KeyboardEvent) {
    if (modals.open) return
    const el = e.target as HTMLElement
    const typing = el.tagName === 'INPUT' || el.tagName === 'TEXTAREA' || el.tagName === 'SELECT'
    if (typing) {
      if (e.key === 'Escape') (el as HTMLInputElement).blur()
      return
    }
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'a') {
      e.preventDefault()
      sel = new Set(list.map((b) => b.id))
      return
    }
    if (e.ctrlKey || e.metaKey || e.altKey) return
    const cols = prefs.view === 'list' ? 1 : colCount()
    const move = (d: number) => {
      e.preventDefault()
      cursor = Math.max(0, Math.min(list.length - 1, (cursor < 0 ? 0 : cursor) + d))
      grid?.reveal(cursor)
    }
    switch (e.key) {
      case '/':
        e.preventDefault()
        searchEl.focus()
        searchEl.select()
        break
      case 'a':
      case 'n':
        // or the letter lands in the dialog's first field
        e.preventDefault()
        dialog = {}
        break
      case 'v':
        setPref('view', prefs.view === 'grid' ? 'list' : 'grid')
        break
      case 'r':
        setPref('status', prefs.status === 'rec' ? 'all' : 'rec')
        break
      case 'ArrowRight':
        move(1)
        break
      case 'ArrowLeft':
        move(-1)
        break
      case 'ArrowDown':
        move(cols)
        break
      case 'ArrowUp':
        move(-cols)
        break
      case 'Enter':
        if (list[cursor]) openId = list[cursor].id
        break
      case ' ':
      case 'x':
        if (list[cursor]) {
          e.preventDefault()
          select(list[cursor], e as unknown as MouseEvent)
        }
        break
      case 's':
        if (list[cursor]) toggle(list[cursor])
        break
      case 'Delete':
        if (sel.size) bulk('remove')
        break
      case 'Escape':
        if (sel.size) sel = new Set()
        else if (ui.search) ui.search = ''
        cursor = -1
        break
    }
  }

  function colCount(): number {
    const win = document.querySelector<HTMLElement>('.models .win')
    return win ? getComputedStyle(win).gridTemplateColumns.split(' ').length : 1
  }
</script>

<svelte:window onkeydown={onkey} onclick={() => (menu = false)} />

<div class="models">
  <div class="bar">
    <div class="search">
      <Icon name="search" size={16} />
      <input bind:this={searchEl} type="search" placeholder="Search models  ( / )" bind:value={ui.search} oninput={() => grid?.toTop()} />
    </div>
    <select class="site" value={prefs.site} onchange={(e) => setPref('site', e.currentTarget.value)} aria-label="Site">
      <option value="">All sites ({all.length})</option>
      {#each app.sites.filter((s) => siteCounts.has(s.slug)) as s (s.slug)}
        <option value={s.slug}>{s.name} ({siteCounts.get(s.slug)})</option>
      {/each}
    </select>
    <select class="sort" value={prefs.sort} onchange={(e) => setPref('sort', e.currentTarget.value)} aria-label="Sort">
      {#each Object.entries(SORTS) as [id, [label]] (id)}
        <option value={id}>Sort: {label}</option>
      {/each}
    </select>
    <div class="seg">
      <button class="icon" class:on={prefs.view === 'grid'} title="Grid (v)" onclick={() => setPref('view', 'grid')}><Icon name="grid" /></button>
      <button class="icon" class:on={prefs.view === 'list'} title="List (v)" onclick={() => setPref('view', 'list')}><Icon name="list" /></button>
    </div>
    {#if prefs.view === 'grid'}
      <input class="size" type="range" min="140" max="420" step="20" value={prefs.tile} oninput={(e) => setPref('tile', +e.currentTarget.value)} title="Tile size" aria-label="Tile size" />
    {/if}
    <span class="grow"></span>
    <button class="primary" onclick={() => (dialog = {})}><Icon name="plus" size={16} /> <span class="lbl">Add</span></button>
    <div class="menu-wrap">
      <button class="icon" aria-label="More" onclick={(e) => (e.stopPropagation(), (menu = !menu))}><Icon name="more" /></button>
      {#if menu}
        <div class="menu card">
          <button class="ghost" onclick={() => global('/start-all', 'Start every model?')}><Icon name="play" size={15} /> Start all</button>
          <button class="ghost" onclick={() => global('/stop-all', 'Stop every model? Running recordings end.')}><Icon name="stop" size={15} /> Stop all</button>
          <button class="ghost" onclick={() => global('/resync-all', 'Resync every model with its site?')}><Icon name="sync" size={15} /> Resync all</button>
          <button class="ghost" onclick={() => ((sel = new Set(list.map((b) => b.id))), (menu = false))}><Icon name="check" size={15} /> Select all shown</button>
        </div>
      {/if}
    </div>
  </div>

  <div class="chips">
    {#each FILTERS as [id, label] (id)}
      <button class="chip" class:on={prefs.status === id} onclick={() => setPref('status', id)}>
        {label} <b>{counts[id]}</b>
      </button>
    {/each}
  </div>

  {#if sel.size}
    <div class="selbar">
      <b>{sel.size} selected</b>
      <button class="small" disabled={busy} onclick={() => bulk('start')}><Icon name="play" size={14} /> Start</button>
      <button class="small" disabled={busy} onclick={() => bulk('stop')}><Icon name="stop" size={14} /> Stop</button>
      <button class="small" disabled={busy} onclick={() => bulk('restart')}><Icon name="restart" size={14} /> Restart</button>
      <button class="small" disabled={busy} onclick={() => bulk('resync')}><Icon name="sync" size={14} /> Resync</button>
      <button class="small" disabled={busy} onclick={() => bulk('proxy', { useProxy: true })}><Icon name="shield" size={14} /> Proxy on</button>
      <button class="small" disabled={busy} onclick={() => bulk('proxy', { useProxy: false })}>Proxy off</button>
      <button class="small" disabled={busy} onclick={() => bulk('move')}><Icon name="move" size={14} /> Move files</button>
      <button class="small danger" disabled={busy} onclick={() => bulk('remove')}><Icon name="trash" size={14} /> Remove</button>
      <span class="grow"></span>
      <button class="small ghost" onclick={() => (sel = new Set(list.map((b) => b.id)))}>All {list.length}</button>
      <button class="small ghost" onclick={() => (sel = new Set())}>Clear</button>
    </div>
  {/if}

  <div class="body">
    {#if !app.loaded}
      <div class="empty">Loading models…</div>
    {:else if !list.length}
      <div class="empty">
        {#if all.length}
          <div>No model matches these filters.</div>
          <button onclick={() => ((ui.search = ''), setPref('status', 'all'), setPref('site', ''))}>Clear filters</button>
        {:else}
          <div>No models yet.</div>
          <button class="primary" onclick={() => (dialog = {})}><Icon name="plus" size={16} /> Add the first one</button>
        {/if}
      </div>
    {:else if prefs.view === 'grid'}
      <VirtualGrid bind:this={grid} items={list} key={(b) => b.id} minCol={prefs.tile} extra={48} gap={12}>
        {#snippet item(b: Bot, i: number)}
          <Tile bot={b} color={colorOf(b.siteSlug)} width={prefs.tile + 60} selected={sel.has(b.id)} selecting={sel.size > 0} focused={i === cursor} onopen={(x) => (openId = x.id)} onselect={select} ontoggle={toggle} />
        {/snippet}
      </VirtualGrid>
    {:else}
      <VirtualGrid bind:this={grid} items={list} key={(b) => b.id} rowHeight={54} pad={0}>
        {#snippet item(b: Bot, i: number)}
          <Row bot={b} color={colorOf(b.siteSlug)} selected={sel.has(b.id)} selecting={sel.size > 0} focused={i === cursor} onopen={(x) => (openId = x.id)} onselect={select} ontoggle={toggle} />
        {/snippet}
      </VirtualGrid>
    {/if}
  </div>
</div>

{#if opened}
  <Detail bot={opened} color={colorOf(opened.siteSlug)} onclose={() => (openId = null)} onedit={(b) => ((openId = null), (dialog = { edit: b }))} />
{/if}
{#if dialog}
  <ModelDialog edit={dialog.edit} onclose={() => (dialog = null)} />
{/if}

<style>
  .models {
    height: 100%;
    display: flex;
    flex-direction: column;
    container-type: inline-size;
  }
  .bar {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 12px 16px 8px;
    flex-wrap: wrap;
  }
  .search {
    position: relative;
    flex: 1 1 220px;
    max-width: 380px;
    color: var(--faint);
  }
  .search :global(svg) {
    position: absolute;
    left: 10px;
    top: 9px;
    pointer-events: none;
  }
  .search input {
    padding-left: 32px;
  }
  .site,
  .sort {
    width: auto;
    max-width: 190px;
  }
  .seg {
    display: flex;
    border: 1px solid var(--line-2);
    border-radius: 8px;
    overflow: hidden;
  }
  .seg button {
    border-radius: 0;
    height: 32px;
  }
  .size {
    width: 90px;
    accent-color: var(--accent);
  }
  .menu-wrap {
    position: relative;
  }
  .menu {
    position: absolute;
    right: 0;
    top: 38px;
    z-index: 20;
    display: grid;
    padding: 6px;
    min-width: 190px;
    box-shadow: 0 16px 40px rgb(0 0 0 / 0.5);
  }
  .menu button {
    justify-content: flex-start;
    color: var(--text);
  }
  .chips {
    display: flex;
    gap: 6px;
    padding: 0 16px 10px;
    overflow-x: auto;
    scrollbar-width: none;
  }
  .chip {
    height: 28px;
    padding: 0 10px;
    border-radius: 999px;
    font-size: 13px;
    background: transparent;
    border-color: var(--line);
    color: var(--muted);
    flex: none;
  }
  .chip b {
    font-weight: 600;
    color: var(--faint);
    font-variant-numeric: tabular-nums;
  }
  .chip.on {
    background: var(--accent-bg);
    border-color: var(--accent-line);
    color: var(--accent);
  }
  .chip.on b {
    color: var(--accent);
  }
  .selbar {
    display: flex;
    align-items: center;
    gap: 6px;
    flex-wrap: wrap;
    margin: 0 16px 10px;
    padding: 8px 10px;
    border-radius: var(--radius);
    background: var(--sel-bg);
    border: 1px solid var(--accent-line);
  }
  .selbar b {
    margin-right: 6px;
  }
  .body {
    flex: 1;
    min-height: 0;
    border-top: 1px solid var(--line);
  }
  @container (max-width: 640px) {
    .sort,
    .size,
    .lbl {
      display: none;
    }
    .site {
      max-width: 130px;
    }
    .bar {
      padding: 10px 10px 8px;
    }
    .chips {
      padding: 0 10px 8px;
    }
  }
</style>
