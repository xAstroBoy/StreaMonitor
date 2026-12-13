<script lang="ts">
  import { onMount } from 'svelte'
  import { app, bots, checkAuth, logout, prefs, toasts, toggleTheme } from './lib/store.svelte'
  import { bytes, isLive } from './lib/util'
  import Icon from './ui/Icon.svelte'
  import Modal, { modals } from './ui/Modal.svelte'
  import Login from './views/Login.svelte'
  import Models from './views/Models.svelte'
  import Groups from './views/Groups.svelte'
  import Files from './views/Files.svelte'
  import Logs from './views/Logs.svelte'
  import Settings from './views/Settings.svelte'

  const VIEWS = [
    ['models', 'Models', 'users'],
    ['groups', 'Groups', 'link'],
    ['files', 'Files', 'folder'],
    ['logs', 'Logs', 'logs'],
    ['settings', 'Settings', 'settings'],
  ] as const
  type View = (typeof VIEWS)[number][0]

  const fromHash = (): View => {
    const h = location.hash.replace(/^#\/?/, '')
    return (VIEWS.find((v) => v[0] === h)?.[0] ?? 'models') as View
  }
  let view = $state<View>(fromHash())
  let help = $state(false)

  const stats = $derived.by(() => {
    app.rev
    let rec = 0
    let live = 0
    let speed = 0
    for (const b of bots.values()) {
      if (b.recording) rec++
      if (isLive(b)) live++
    }
    return { total: bots.size, rec, live, speed }
  })
  const usedPct = $derived(app.disk && app.disk.totalBytes ? Math.round(100 * (1 - app.disk.freeBytes / app.disk.totalBytes)) : 0)

  $effect(() => {
    document.title = stats.rec ? `(${stats.rec}) StreaMonitor` : 'StreaMonitor'
  })

  function go(v: View) {
    view = v
    history.replaceState(null, '', `#/${v}`)
  }

  function onkey(e: KeyboardEvent) {
    if (modals.open || !app.authed || e.ctrlKey || e.metaKey || e.altKey) return
    const el = e.target as HTMLElement
    if (el.tagName === 'INPUT' || el.tagName === 'TEXTAREA' || el.tagName === 'SELECT') return
    const n = Number(e.key)
    if (n >= 1 && n <= VIEWS.length) go(VIEWS[n - 1][0])
    else if (e.key === '?') help = true
    else if (e.key === 't') toggleTheme()
  }

  onMount(() => {
    checkAuth()
  })

  const KEYS: [string, string][] = [
    ['1 – 5', 'Models, Groups, Files, Logs, Settings'],
    ['/', 'Search models'],
    ['a', 'Add models'],
    ['v', 'Grid / list'],
    ['r', 'Show only what is recording'],
    ['← ↑ → ↓', 'Move between models'],
    ['Enter', 'Open the model'],
    ['Space', 'Select the model'],
    ['s', 'Start / stop the model'],
    ['Shift + click', 'Select a range'],
    ['Ctrl + A', 'Select all shown'],
    ['Delete', 'Remove the selected models'],
    ['Esc', 'Clear selection, close'],
    ['Ctrl + S', 'Save settings'],
    ['T', 'Light or dark theme'],
    ['?', 'This list'],
  ]
</script>

<svelte:window onkeydown={onkey} onhashchange={() => (view = fromHash())} />

{#if app.authed === null}
  <div class="boot">StreaMonitor</div>
{:else if !app.authed}
  <Login />
{:else}
  <div class="shell">
    <aside>
      <div class="logo" title="StreaMonitor {app.version}"><span class="dot" class:pulse={stats.rec > 0}></span><b>StreaMonitor</b></div>
      <nav>
        {#each VIEWS as [id, label, icon], i (id)}
          <button class="ghost nav" class:on={view === id} onclick={() => go(id)} title="{label} ({i + 1})">
            <Icon name={icon} size={19} /><span>{label}</span>
            {#if id === 'models' && stats.rec}<i class="count">{stats.rec}</i>{/if}
          </button>
        {/each}
      </nav>
      <div class="side-foot">
        {#if app.disk}
          <div class="diskbox" title="{bytes(app.disk.freeBytes)} free of {bytes(app.disk.totalBytes)}">
            <div class="row"><span class="muted">Disk</span><span class="grow"></span><span>{bytes(app.disk.freeBytes)} free</span></div>
            <div class="meter"><div style:width="{usedPct}%" class:warn={usedPct > 90}></div></div>
          </div>
        {/if}
        <button class="ghost nav" onclick={toggleTheme} title="Switch theme (T)">
          <Icon name={prefs.theme === 'light' ? 'moon' : 'sun'} size={19} /><span>{prefs.theme === 'light' ? 'Dark theme' : 'Light theme'}</span>
        </button>
        <button class="ghost nav" onclick={() => (help = true)}><Icon name="help" size={19} /><span>Shortcuts</span></button>
        <button class="ghost nav" onclick={logout}><Icon name="out" size={19} /><span>Sign out</span></button>
      </div>
    </aside>

    <main>
      <header>
        <div class="stat"><b>{stats.total}</b> models</div>
        <div class="stat t-live"><span class="dot"></span><b>{stats.live}</b> live</div>
        <div class="stat t-rec"><span class="dot" class:pulse={stats.rec > 0}></span><b>{stats.rec}</b> recording</div>
        <span class="grow"></span>
        <div class="conn" class:off={!app.connected} title={app.connected ? 'Live updates on' : 'Reconnecting…'}>
          <span class="dot" class:pulse={!app.connected}></span>{app.connected ? 'live' : 'reconnecting'}
        </div>
      </header>
      <section>
        {#if view === 'models'}<Models />
        {:else if view === 'groups'}<Groups />
        {:else if view === 'files'}<Files />
        {:else if view === 'logs'}<Logs />
        {:else}<Settings />{/if}
      </section>
    </main>
  </div>
{/if}

{#if help}
  <Modal title="Keyboard shortcuts" onclose={() => (help = false)}>
    <dl class="keys">
      {#each KEYS as [k, what] (k)}
        <dt><kbd>{k}</kbd></dt>
        <dd>{what}</dd>
      {/each}
    </dl>
  </Modal>
{/if}

<div class="toasts" aria-live="polite">
  {#each toasts as t (t.id)}
    <div class="toast {t.kind}">{t.text}</div>
  {/each}
</div>

<style>
  .boot {
    height: 100%;
    display: grid;
    place-items: center;
    color: var(--faint);
    font-weight: 600;
  }
  .shell {
    height: 100dvh;
    display: grid;
    grid-template-columns: 200px minmax(0, 1fr);
  }
  aside {
    display: flex;
    flex-direction: column;
    background: var(--bg-1);
    border-right: 1px solid var(--line);
    padding: 12px 8px;
    min-height: 0;
  }
  .logo {
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 6px 10px 14px;
    font-size: 15px;
  }
  .logo .dot {
    width: 10px;
    height: 10px;
    color: var(--rec);
  }
  nav {
    display: grid;
    gap: 2px;
  }
  .nav {
    justify-content: flex-start;
    gap: 10px;
    height: 36px;
    width: 100%;
  }
  .nav.on {
    border-color: transparent;
  }
  .count {
    margin-left: auto;
    font-style: normal;
    font-size: 11.5px;
    font-weight: 700;
    padding: 1px 7px;
    border-radius: 999px;
    background: var(--rec);
    color: #fff;
  }
  .side-foot {
    margin-top: auto;
    display: grid;
    gap: 2px;
  }
  .diskbox {
    padding: 8px 10px 10px;
    font-size: 12.5px;
  }
  .meter {
    height: 5px;
    border-radius: 3px;
    background: var(--bg-3);
    margin-top: 6px;
    overflow: hidden;
  }
  .meter div {
    height: 100%;
    background: var(--accent);
  }
  .meter .warn {
    background: var(--rec);
  }
  main {
    display: flex;
    flex-direction: column;
    min-width: 0;
    min-height: 0;
    height: 100dvh;
  }
  header {
    display: flex;
    align-items: center;
    gap: 18px;
    height: 44px;
    padding: 0 16px;
    border-bottom: 1px solid var(--line);
    background: var(--bg-1);
    font-size: 13px;
    flex: none;
  }
  .stat {
    display: flex;
    align-items: center;
    gap: 6px;
    color: var(--muted);
    white-space: nowrap;
  }
  .stat b {
    color: var(--text);
    font-variant-numeric: tabular-nums;
  }
  .stat .dot {
    color: var(--c);
  }
  .conn {
    display: flex;
    align-items: center;
    gap: 6px;
    color: var(--live);
    font-size: 12.5px;
  }
  .conn.off {
    color: var(--off);
  }
  section {
    flex: 1;
    min-height: 0;
  }
  .keys {
    display: grid;
    grid-template-columns: auto 1fr;
    gap: 8px 16px;
    margin: 0;
    font-size: 13.5px;
  }
  .keys dd {
    margin: 0;
    color: var(--muted);
  }
  kbd {
    font: 12px ui-monospace, Consolas, monospace;
    padding: 2px 6px;
    border-radius: 5px;
    background: var(--bg-3);
    border: 1px solid var(--line-2);
    white-space: nowrap;
  }
  .toasts {
    position: fixed;
    right: 16px;
    bottom: 16px;
    z-index: 100;
    display: grid;
    gap: 8px;
    justify-items: end;
    pointer-events: none;
  }
  .toast {
    max-width: min(420px, calc(100vw - 32px));
    padding: 9px 12px;
    border-radius: 9px;
    background: var(--toast-bg);
    border: 1px solid var(--line-2);
    border-left: 3px solid var(--live);
    box-shadow: 0 10px 30px rgb(0 0 0 / 0.45);
    font-size: 13px;
    white-space: pre-wrap;
    animation: up 0.16s ease-out;
  }
  .toast.err {
    border-left-color: var(--rec);
  }
  .toast.info {
    border-left-color: var(--accent);
  }
  @keyframes up {
    from {
      opacity: 0;
      transform: translateY(8px);
    }
  }

  /* phones: the side bar becomes a bottom bar */
  @media (max-width: 760px) {
    .shell {
      grid-template-columns: minmax(0, 1fr);
      grid-template-rows: minmax(0, 1fr) auto;
    }
    aside {
      order: 2;
      flex-direction: row;
      padding: 4px 4px calc(4px + env(safe-area-inset-bottom));
      border-right: 0;
      border-top: 1px solid var(--line);
    }
    .logo,
    .side-foot {
      display: none;
    }
    nav {
      grid-auto-flow: column;
      grid-auto-columns: 1fr;
      width: 100%;
    }
    .nav {
      flex-direction: column;
      gap: 2px;
      height: 46px;
      font-size: 11px;
      justify-content: center;
      position: relative;
    }
    .count {
      position: absolute;
      top: 2px;
      left: 54%;
      margin: 0;
    }
    main {
      height: auto;
      min-height: 0;
    }
    header {
      gap: 12px;
      padding: 0 10px;
      height: 38px;
    }
    .toasts {
      bottom: 64px;
      right: 8px;
    }
  }
</style>
