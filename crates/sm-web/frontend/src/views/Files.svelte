<script lang="ts">
  import { onMount } from 'svelte'
  import { act, api, app, toast, tokenQuery } from '../lib/store.svelte'
  import { ago, bytes, cmp } from '../lib/util'
  import Modal from '../ui/Modal.svelte'
  import Icon from '../ui/Icon.svelte'
  import VirtualGrid from '../ui/VirtualGrid.svelte'

  interface Folder {
    root: string
    kind: string
    name: string
    files: number
    bytes: number
    newest: number
    bot?: { username: string; site: string; recording: boolean; running?: boolean }
  }
  interface FileEntry {
    name: string
    bytes: number
    mtime: number
    video: boolean
  }
  interface Job {
    id: string
    kind: string
    folder: string
    output: string
    state: string
    message: string
    log: string
    outputBytes: number
  }

  let roots = $state<{ kind: string; path: string; exists: boolean }[]>([])
  let folders = $state.raw<Folder[]>([])
  let loading = $state(true)
  let search = $state('')
  let kind = $state('')
  let sort = $state<'newest' | 'bytes' | 'name' | 'files'>('newest')
  let open = $state<Folder | null>(null)
  let files = $state.raw<FileEntry[]>([])
  let picked = $state.raw(new Set<string>())
  let jobs = $state.raw<Job[]>([])
  let playing = $state<string | null>(null)
  let deleteSources = $state(false)
  let jobTimer: ReturnType<typeof setTimeout> | undefined

  const shown = $derived.by(() => {
    const q = search.trim().toLowerCase()
    const out = folders.filter((f) => (!kind || f.kind === kind) && (!q || f.name.toLowerCase().includes(q)))
    const by = {
      newest: (a: Folder, b: Folder) => b.newest - a.newest,
      bytes: (a: Folder, b: Folder) => b.bytes - a.bytes,
      files: (a: Folder, b: Folder) => b.files - a.files,
      name: (a: Folder, b: Folder) => cmp(a.name.toLowerCase(), b.name.toLowerCase()),
    }[sort]
    return out.sort(by)
  })
  const totalBytes = $derived(shown.reduce((n, f) => n + f.bytes, 0))
  const usedPct = $derived(app.disk && app.disk.totalBytes ? 100 * (1 - app.disk.freeBytes / app.disk.totalBytes) : 0)
  const pickedBytes = $derived(files.filter((f) => picked.has(f.name)).reduce((n, f) => n + f.bytes, 0))
  const activeJobs = $derived(jobs.some((j) => j.state === 'queued' || j.state === 'running'))

  async function load() {
    loading = true
    try {
      const r = await api('/files/roots')
      roots = r.roots
      folders = r.folders
    } catch (e) {
      toast((e as Error).message, 'err')
    }
    loading = false
  }

  async function loadFiles() {
    if (!open) return
    try {
      const r = await api(`/files?root=${encodeURIComponent(open.root)}&folder=${encodeURIComponent(open.name)}`)
      files = r.files
      picked = new Set([...picked].filter((n) => files.some((f) => f.name === n)))
    } catch (e) {
      toast((e as Error).message, 'err')
      open = null
    }
  }

  async function pollJobs() {
    clearTimeout(jobTimer)
    try {
      const before = activeJobs
      jobs = (await api<Job[]>('/files/jobs')).reverse()
      if (before && !activeJobs) {
        load()
        loadFiles()
      }
    } catch {
      /* next round */
    }
    if (activeJobs) jobTimer = setTimeout(pollJobs, 1500)
  }

  onMount(() => {
    load()
    pollJobs()
    return () => clearTimeout(jobTimer)
  })

  function show(f: Folder) {
    open = f
    files = []
    picked = new Set()
    playing = null
    loadFiles()
  }

  const fileUrl = (name: string, dl = false) =>
    `/api/files/download?root=${encodeURIComponent(open!.root)}&folder=${encodeURIComponent(open!.name)}&file=${encodeURIComponent(name)}${dl ? '&dl=1' : ''}${tokenQuery('&')}`

  function pick(name: string) {
    const next = new Set(picked)
    if (next.has(name)) next.delete(name)
    else next.add(name)
    picked = next
  }

  async function del() {
    if (!open || !picked.size || !confirm(`Delete ${picked.size} file(s) (${bytes(pickedBytes)})? This cannot be undone.`)) return
    const r = await act('/files/delete', 'POST', { root: open.root, folder: open.name, files: [...picked] })
    if (r) {
      toast(`Deleted ${r.deleted.length} file(s), freed ${bytes(r.freedBytes)}${r.skipped.length ? `; skipped ${r.skipped.length} (${r.skipped[0].reason})` : ''}`, r.skipped.length ? 'info' : 'ok')
      picked = new Set()
      loadFiles()
      load()
    }
  }

  async function merge() {
    if (!open) return
    const names = files.filter((f) => f.video && picked.has(f.name)).map((f) => f.name)
    const r = await act('/files/merge', 'POST', { root: open.root, folder: open.name, files: names.length >= 2 ? names.reverse() : [], deleteSources }, 'Merge started')
    if (r) pollJobs()
  }

  async function moveFolder(f: Folder) {
    const r = await act('/files/move', 'POST', { root: f.root, folder: f.name })
    if (r) {
      open = null
      load()
    }
  }

  async function moveAll() {
    if (confirm('Move every finished recording to the unprocessed folder?') && (await act('/files/move', 'POST', { all: true }))) load()
  }

  async function process(body: Record<string, unknown>) {
    const r = await act('/files/process', 'POST', body, 'StripHelper started')
    if (r) pollJobs()
  }
</script>

<div class="files">
  <div class="top">
    <div class="row wrap">
      <h1>Recordings</h1>
      <span class="muted">{shown.length} folders · {bytes(totalBytes)}</span>
      <span class="grow"></span>
      <button class="small" onclick={load} disabled={loading}><Icon name="sync" size={14} /> Refresh</button>
      <button class="small" onclick={moveAll}><Icon name="move" size={14} /> Move all to unprocessed</button>
      <button class="small" onclick={() => process({ all: true })}><Icon name="film" size={14} /> Process unprocessed</button>
    </div>

    {#if app.disk}
      <div class="disk card">
        <Icon name="disk" />
        <div class="grow">
          <div class="row">
            <span>{bytes(app.disk.freeBytes)} free of {bytes(app.disk.totalBytes)}</span>
            <span class="grow"></span>
            <span class="muted">recordings: {bytes(app.disk.downloadDirBytes)} in {app.disk.fileCount} files</span>
          </div>
          <div class="meter"><div style:width="{usedPct}%" class:warn={usedPct > 90}></div></div>
        </div>
      </div>
    {/if}

    {#each jobs.slice(0, 4) as j (j.id)}
      <div class="job card t-{j.state === 'failed' ? 'err' : j.state === 'done' ? 'live' : 'private'}">
        <span class="pill">{j.kind} · {j.state}</span>
        <span class="ell grow" title={j.log}>{j.folder}: {j.message || 'waiting'}</span>
        {#if j.outputBytes}<span class="muted">{bytes(j.outputBytes)}</span>{/if}
      </div>
    {/each}

    <div class="row wrap">
      <input class="search" type="search" placeholder="Filter folders" bind:value={search} />
      <select class="auto" bind:value={kind}>
        <option value="">All roots</option>
        <option value="downloads">downloads</option>
        <option value="unprocessed">unprocessed</option>
      </select>
      <select class="auto" bind:value={sort}>
        <option value="newest">Newest first</option>
        <option value="bytes">Largest first</option>
        <option value="files">Most files</option>
        <option value="name">Name</option>
      </select>
    </div>
  </div>

  <div class="list">
    {#if loading && !folders.length}
      <div class="empty">Reading folders…</div>
    {:else if !shown.length}
      <div class="empty">
        <div>No recording folders{search ? ' match' : ''}.</div>
        {#each roots as r (r.path)}<div class="mono">{r.kind}: {r.path}{r.exists ? '' : ' (missing)'}</div>{/each}
      </div>
    {:else}
      <VirtualGrid items={shown} key={(f) => f.root + '/' + f.name} rowHeight={44} pad={0}>
        {#snippet item(f: Folder)}
          <!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_static_element_interactions -->
          <div class="f" onclick={() => show(f)}>
            <Icon name="folder" size={16} />
            <span class="ell name">{f.name}</span>
            {#if f.bot?.recording}<span class="pill solid t-rec"><span class="dot pulse"></span>REC</span>{/if}
            {#if f.kind !== 'downloads'}<span class="pill" title={f.root}>{f.root.split(/[\\/]/).pop()}</span>{/if}
            <span class="grow"></span>
            <span class="muted n">{f.files} files</span>
            <span class="n b">{bytes(f.bytes)}</span>
            <span class="muted n a">{f.newest ? ago(f.newest) + ' ago' : ''}</span>
          </div>
        {/snippet}
      </VirtualGrid>
    {/if}
  </div>
</div>

{#if open}
  <Modal title={open.name} wide onclose={() => (open = null)}>
    <div class="mono muted path">{open.root}</div>
    {#if playing}
      <!-- svelte-ignore a11y_media_has_caption -->
      <video class="player" src={fileUrl(playing)} controls autoplay onerror={() => (toast('This browser cannot play that file; download it instead', 'info'), (playing = null))}></video>
    {/if}
    <div class="row wrap tools">
      <button class="small" onclick={() => (picked = picked.size === files.length ? new Set() : new Set(files.map((f) => f.name)))}>
        {picked.size === files.length && files.length ? 'Select none' : 'Select all'}
      </button>
      <button class="small danger" disabled={!picked.size} onclick={del}><Icon name="trash" size={14} /> Delete {picked.size || ''}</button>
      <button class="small" disabled={files.filter((f) => f.video).length < 2} onclick={merge} title="Joins the selected videos (or all of them) into one file without re-encoding">
        <Icon name="merge" size={14} /> Merge {picked.size >= 2 ? picked.size : 'all'}
      </button>
      <label class="check small"><input type="checkbox" bind:checked={deleteSources} /> delete sources after merge</label>
      <span class="grow"></span>
      {#if open.kind === 'downloads'}
        <button class="small" onclick={() => moveFolder(open!)}><Icon name="move" size={14} /> To unprocessed</button>
      {/if}
      <button class="small" onclick={() => process({ root: open!.root, folder: open!.name })}><Icon name="film" size={14} /> Process</button>
    </div>
    {#if picked.size}<div class="muted sel">{picked.size} selected · {bytes(pickedBytes)}</div>{/if}
    <table>
      <tbody>
        {#each files as f (f.name)}
          <tr>
            <td class="c"><input type="checkbox" checked={picked.has(f.name)} onchange={() => pick(f.name)} aria-label="Select {f.name}" /></td>
            <td class="fname mono">{f.name}</td>
            <td class="r">{bytes(f.bytes)}</td>
            <td class="r muted">{new Date(f.mtime).toLocaleString()}</td>
            <td class="r acts">
              {#if f.video}<button class="icon small" title="Play in the browser" onclick={() => (playing = f.name)}><Icon name="play" size={14} /></button>{/if}
              <a class="dl" href={fileUrl(f.name, true)} title="Download" download><Icon name="down" size={15} /></a>
            </td>
          </tr>
        {:else}
          <tr><td class="muted">No files.</td></tr>
        {/each}
      </tbody>
    </table>
  </Modal>
{/if}

<style>
  .files {
    height: 100%;
    display: flex;
    flex-direction: column;
  }
  .top {
    padding: 16px 16px 10px;
    display: grid;
    gap: 10px;
  }
  h1 {
    font-size: 18px;
  }
  .disk,
  .job {
    display: flex;
    align-items: center;
    gap: 12px;
    padding: 10px 12px;
    font-size: 13px;
  }
  .meter {
    height: 6px;
    border-radius: 3px;
    background: var(--bg-1);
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
  .search {
    max-width: 280px;
  }
  .auto {
    width: auto;
  }
  .list {
    flex: 1;
    min-height: 0;
    border-top: 1px solid var(--line);
  }
  .f {
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 0 16px;
    border-bottom: 1px solid var(--line);
    cursor: pointer;
    color: var(--muted);
    contain: strict;
  }
  .f:hover {
    background: var(--row-hover);
  }
  .name {
    color: var(--text);
    font-weight: 500;
  }
  .n {
    font-size: 13px;
    white-space: nowrap;
    font-variant-numeric: tabular-nums;
  }
  .b {
    width: 76px;
    text-align: right;
    color: var(--text);
  }
  .a {
    width: 84px;
    text-align: right;
  }
  .path {
    margin-bottom: 10px;
    word-break: break-all;
  }
  .player {
    width: 100%;
    max-height: 50vh;
    background: #000;
    border-radius: 8px;
    margin-bottom: 10px;
  }
  .tools {
    margin-bottom: 8px;
  }
  .sel {
    font-size: 13px;
    margin-bottom: 6px;
  }
  .small {
    font-size: 13px;
  }
  td.c {
    width: 28px;
  }
  td.r {
    text-align: right;
    white-space: nowrap;
    font-size: 13px;
  }
  .fname {
    word-break: break-all;
  }
  .acts {
    display: flex;
    justify-content: flex-end;
    align-items: center;
    gap: 2px;
  }
  .dl {
    display: inline-grid;
    place-items: center;
    width: 28px;
    height: 28px;
    color: var(--muted);
    border-radius: 8px;
  }
  .dl:hover {
    background: var(--bg-3);
    color: var(--text);
  }
  @media (max-width: 640px) {
    .a,
    td.muted.r {
      display: none;
    }
  }
</style>
