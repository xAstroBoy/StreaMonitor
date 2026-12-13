<script lang="ts">
  import { onMount } from 'svelte'
  import { act, api, app, logout, prefs, savePrefs, toast, toggleTheme } from '../lib/store.svelte'
  import { clone, getPath, setPath } from '../lib/util'
  import Icon from '../ui/Icon.svelte'

  // Editor for AppConfig (app_config.json keys). Only the keys that were
  // changed are sent, so a setting this page does not know is never lost.
  type Field = { k: string; label: string; type: 'text' | 'number' | 'bool' | 'select' | 'password'; options?: [string | number, string][]; hint?: string; step?: number; wide?: boolean }
  const text = (k: string, label: string, hint?: string, wide = false): Field => ({ k, label, type: 'text', hint, wide })
  const num = (k: string, label: string, hint?: string, step = 1): Field => ({ k, label, type: 'number', hint, step })
  const bool = (k: string, label: string, hint?: string): Field => ({ k, label, type: 'bool', hint })
  const sel = (k: string, label: string, options: [string | number, string][], hint?: string): Field => ({ k, label, type: 'select', options, hint })

  const SECTIONS: { id: string; title: string; fields: Field[] }[] = [
    {
      id: 'recording',
      title: 'Recording',
      fields: [
        text('downloads_dir', 'Downloads folder', undefined, true),
        sel('container', 'Container', [['mkv', 'MKV'], ['mp4', 'MP4'], ['ts', 'MPEG-TS']]),
        sel('resolution', 'Wanted resolution', [[99999, 'Best available'], [2160, '2160p'], [1440, '1440p'], [1080, '1080p'], [720, '720p'], [480, '480p'], [360, '360p']]),
        sel('resolution_pref', 'When that resolution is missing', [['closest', 'Closest'], ['exact', 'Exact only'], ['exact_or_least_higher', 'Next higher'], ['exact_or_highest_lower', 'Next lower']]),
        sel('recording_mode', 'Split recordings', [[0, 'No, one file per stream'], [1, 'By size'], [2, 'By duration']]),
        num('chunk_size_mb', 'Chunk size (MB)', '50 – 10000'),
        num('chunk_duration_min', 'Chunk duration (min)', '1 – 1440'),
        num('segment_time', 'Segment time (s)', '0 = off'),
        text('filename_format', 'File name', '{model} {site} {datetime}', true),
        text('folder_format', 'Folder name', '{model} {site}', true),
        num('resume_grace_sec', 'Continue in the same file after a gap of up to (s)'),
        num('max_concurrent_recordings', 'Recordings at the same time', '0 = unlimited'),
        text('completed_dir', 'Move finished recordings to', 'empty = leave them in the downloads folder', true),
        text('post_process_command', 'Run for every finished recording', '{file} {site} {username} {dir}', true),
        bool('split_on_orientation_change', 'Start a new file when a mobile stream rotates'),
        num('min_free_disk_percent', 'Stop below free disk (%)', undefined, 0.5),
        bool('auto_remove_non_existent', 'Remove models whose account no longer exists'),
        bool('spy_private_enabled', 'Record private shows when a spy stream exists'),
        { k: 'stripchat_cookies', label: 'StripChat cookies', type: 'password', hint: 'leave empty to keep the stored value', wide: true },
      ],
    },
    {
      id: 'previews',
      title: 'Previews and thumbnails',
      fields: [
        bool('enable_preview_capture', 'Capture live preview frames', 'needed for the live tiles in this dashboard'),
        bool('thumbnail_enabled', 'Write a contact sheet for each recording'),
        num('thumbnail_width', 'Contact sheet width (px)'),
        num('thumbnail_columns', 'Columns'),
        num('thumbnail_rows', 'Rows'),
      ],
    },
    {
      id: 'network',
      title: 'Network',
      fields: [
        text('user_agent', 'User agent', undefined, true),
        num('http_timeout_sec', 'HTTP timeout (s)'),
        num('startup_stagger_ms', 'Gap between first status checks (ms)', '0 = all at once'),
        bool('verify_ssl', 'Verify TLS certificates'),
        bool('vpn_enabled', 'A VPN is in use'),
        bool('proxy_enabled', 'Use proxies'),
        bool('proxy_auto_disable', 'Disable a failing proxy for a while'),
        num('proxy_max_failures', 'Failures before a proxy is disabled'),
        num('proxy_disable_sec', 'Disabled for (s)'),
      ],
    },
    {
      id: 'encoding',
      title: 'Encoding',
      fields: [
        sel('encoding.encoder', 'Encoder', [['copy', 'Copy (no re-encode)'], ['x265', 'x265'], ['x264', 'x264'], ['nvenc_hevc', 'NVENC HEVC'], ['nvenc_h264', 'NVENC H.264']]),
        bool('encoding.enableCuda', 'CUDA decoding'),
        num('encoding.crf', 'CRF'),
        text('encoding.preset', 'Preset'),
        bool('encoding.copyAudio', 'Copy audio'),
        num('encoding.audioBitrate', 'Audio bitrate (kb/s)'),
        num('encoding.maxWidth', 'Max width', '0 = no limit'),
        num('encoding.maxHeight', 'Max height', '0 = no limit'),
        num('encoding.threads', 'Threads', '0 = auto'),
      ],
    },
    {
      id: 'ffmpeg',
      title: 'FFmpeg',
      fields: [
        text('ffmpeg_path', 'ffmpeg', undefined, true),
        text('n_m3u8dl_path', 'N_m3u8DL-RE', undefined, true),
        num('ffmpeg.live_last_segments', 'Start this many segments back'),
        num('ffmpeg.rw_timeout_sec', 'Read/write timeout (s)'),
        num('ffmpeg.socket_timeout_sec', 'Socket timeout (s)'),
        num('ffmpeg.reconnect_delay_max', 'Max reconnect delay (s)'),
        num('ffmpeg.max_restarts', 'Max restarts'),
        num('ffmpeg.graceful_quit_timeout_sec', 'Graceful quit timeout (s)'),
        num('ffmpeg.startup_grace_sec', 'Startup grace (s)'),
        num('ffmpeg.suspect_stall_sec', 'Suspect a stall after (s)'),
        num('ffmpeg.stall_same_time_sec', 'Stall when time stands still for (s)'),
        num('ffmpeg.speed_low_threshold', 'Low speed threshold', undefined, 0.05),
        num('ffmpeg.speed_low_sustain_sec', 'Low speed for (s)'),
        num('ffmpeg.max_single_lag_sec', 'Max single lag (s)'),
        num('ffmpeg.playlist_probe_interval_sec', 'Playlist probe interval (s)'),
        text('ffmpeg.probe_size', 'Probe size'),
        text('ffmpeg.analyze_duration', 'Analyze duration'),
      ],
    },
    {
      id: 'web',
      title: 'Web access',
      fields: [
        bool('web_enabled', 'Web dashboard enabled'),
        text('web_host', 'Listen address', '0.0.0.0 = every interface; applies after a restart'),
        num('web_port', 'Port', 'applies after a restart'),
        text('web_username', 'User name'),
        { k: 'web_password', label: 'New password', type: 'password', hint: 'leave empty to keep the current one' },
      ],
    },
    {
      id: 'app',
      title: 'Application',
      fields: [
        sel('log_level', 'Log level', [['debug', 'Debug'], ['info', 'Info'], ['warn', 'Warnings'], ['error', 'Errors']]),
        text('log_dir', 'Log folder', 'empty = the config folder', true),
        bool('debug', 'Debug mode'),
        bool('minimize_to_tray', 'Minimize to the tray'),
        bool('auto_start_on_login', 'Start with Windows'),
        bool('incognito_mode', 'Incognito mode'),
      ],
    },
  ]

  const PROXY_TYPES = ['http', 'https', 'socks4', 'socks4a', 'socks5', 'socks5h']

  let saved = $state.raw<any>(null)
  let draft = $state<any>(null)

  // Everything the server sends and no section above names is still
  // editable: it is drawn from its JSON value, so a setting added to
  // AppConfig shows up here without a change to this page.
  const NAMED = new Set(SECTIONS.flatMap((s) => s.fields.map((f) => f.k)))
  const HIDDEN = new Set(['config_dir', 'proxies', 'site_options', 'encoding', 'ffmpeg', 'web_password', 'stripchat_cookies', 'proxy_count'])
  const SITE_NAMED = new Set(['enabled', 'quality'])
  const title = (k: string) => {
    const s = k.replace(/_/g, ' ').replace(/\b(sec|ms|mb|min)$/, '($1)')
    return s.charAt(0).toUpperCase() + s.slice(1)
  }
  const extraKeys = $derived(draft ? Object.keys(draft).filter((k) => !NAMED.has(k) && !HIDDEN.has(k) && !k.endsWith('_set')) : [])
  const subExtra = (id: string) => (draft?.[id] && typeof draft[id] === 'object' ? Object.keys(draft[id]).filter((k) => !NAMED.has(`${id}.${k}`)) : [])
  const siteExtra = $derived.by(() => {
    const keys = new Set<string>()
    for (const o of Object.values(draft?.site_options ?? {})) for (const k of Object.keys(o as object)) if (!SITE_NAMED.has(k)) keys.add(k)
    return [...keys]
  })
  // a value of each of those keys, to know its type for a site that lacks it
  const siteSample = $derived.by(() => {
    const out: Record<string, unknown> = {}
    for (const o of Object.values(draft?.site_options ?? {}) as Record<string, unknown>[]) for (const k of siteExtra) out[k] ??= o[k]
    return out
  })
  // text of the JSON boxes while it is being typed (it may not parse yet)
  let jsonText = $state<Record<string, string>>({})
  let jsonBad = $state<Record<string, boolean>>({})
  function setJson(path: string, textValue: string) {
    jsonText[path] = textValue
    try {
      setPath(draft, path, JSON.parse(textValue))
      jsonBad[path] = false
    } catch {
      jsonBad[path] = true
    }
  }
  const badCount = $derived(Object.values(jsonBad).filter(Boolean).length)

  let saving = $state(false)
  let section = $state('recording')
  let importing = $state(false)

  const dirtyKeys = $derived.by(() => {
    if (!saved || !draft) return []
    return Object.keys(draft).filter((k) => JSON.stringify(draft[k]) !== JSON.stringify(saved[k]))
  })

  async function load() {
    try {
      const cfg = await api('/config?native=1')
      cfg.stripchat_cookies = ''
      cfg.site_options ??= {}
      for (const s of app.sites) cfg.site_options[s.slug] ??= { enabled: true, quality: 0 }
      saved = cfg
      reset()
    } catch (e) {
      toast((e as Error).message, 'err')
    }
  }
  onMount(load)

  function reset() {
    draft = clone(saved)
    jsonText = {}
    jsonBad = {}
  }

  async function save() {
    if (!dirtyKeys.length) return
    if (badCount) {
      toast('A JSON value does not parse yet; fix it or discard', 'err')
      return
    }
    saving = true
    const patch: Record<string, unknown> = {}
    for (const k of dirtyKeys) patch[k] = draft[k]
    const r = await act('/config', 'PUT', patch)
    saving = false
    if (!r) return
    if (r.loginRequired) {
      toast('Login changed: sign in again', 'info')
      logout()
      return
    }
    await load()
  }

  function setNum(k: string, v: string) {
    const n = Number(v)
    if (v !== '' && !Number.isNaN(n)) setPath(draft, k, n)
  }

  function onSelect(f: Field, v: string) {
    const opt = f.options!.find((o) => String(o[0]) === v)
    setPath(draft, f.k, opt ? opt[0] : v)
  }

  async function importFile(e: Event) {
    const file = (e.currentTarget as HTMLInputElement).files?.[0]
    if (!file) return
    importing = true
    await act('/import-config', 'POST', await file.text())
    importing = false
    ;(e.currentTarget as HTMLInputElement).value = ''
  }

  async function shutdown() {
    if (confirm('Stop StreaMonitor? Every recording ends and this page goes offline.')) await act('/shutdown')
  }

  function onkey(e: KeyboardEvent) {
    if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 's') {
      e.preventDefault()
      save()
    }
  }
</script>

<svelte:window onkeydown={onkey} />

<!-- one setting, drawn from the type of its JSON value -->
{#snippet auto(path: string, label: string)}
  {@const v = getPath(draft, path)}
  {#if typeof v === 'boolean'}
    <label class="check wide">
      <input type="checkbox" checked={v} onchange={(e) => setPath(draft, path, e.currentTarget.checked)} />
      <span>{label}</span>
    </label>
  {:else if typeof v === 'number'}
    <label class="field">
      <span>{label}</span>
      <input type="number" step="any" value={v} oninput={(e) => setNum(path, e.currentTarget.value)} />
    </label>
  {:else if typeof v === 'string'}
    <label class="field wide">
      <span>{label}</span>
      <input type="text" spellcheck="false" value={v} oninput={(e) => setPath(draft, path, e.currentTarget.value)} />
    </label>
  {:else}
    <label class="field wide">
      <span>{label} <small>— JSON{#if jsonBad[path]} · <b class="bad">does not parse</b>{/if}</small></span>
      <textarea
        class="json"
        class:invalid={jsonBad[path]}
        spellcheck="false"
        rows={Math.min(14, Math.max(2, JSON.stringify(v ?? null, null, 2).split('\n').length))}
        value={jsonText[path] ?? JSON.stringify(v ?? null, null, 2)}
        oninput={(e) => setJson(path, e.currentTarget.value)}
      ></textarea>
    </label>
  {/if}
{/snippet}

<div class="settings">
  <nav>
    {#each SECTIONS as s (s.id)}
      <button class="ghost" class:on={section === s.id} onclick={() => (section = s.id)}>{s.title}</button>
    {/each}
    <button class="ghost" class:on={section === 'proxies'} onclick={() => (section = 'proxies')}>Proxies</button>
    <button class="ghost" class:on={section === 'sites'} onclick={() => (section = 'sites')}>Sites</button>
    {#if extraKeys.length}
      <button class="ghost" class:on={section === 'more'} onclick={() => (section = 'more')}>More settings</button>
    {/if}
    <button class="ghost" class:on={section === 'dash'} onclick={() => (section = 'dash')}>This dashboard</button>
    <button class="ghost" class:on={section === 'tools'} onclick={() => (section = 'tools')}>Tools</button>
  </nav>

  <div class="pane">
    {#if !draft}
      <div class="empty">Loading settings…</div>
    {:else}
      {#each SECTIONS.filter((s) => s.id === section) as s (s.id)}
        <h2>{s.title}</h2>
        <div class="form">
          {#each s.fields as f (f.k)}
            {#if f.type === 'bool'}
              <label class="check wide">
                <input type="checkbox" checked={!!getPath(draft, f.k)} onchange={(e) => setPath(draft, f.k, e.currentTarget.checked)} />
                <span>{f.label}{#if f.hint}<small> — {f.hint}</small>{/if}</span>
              </label>
            {:else}
              <label class="field" class:wide={f.wide}>
                <span>{f.label}{#if f.hint}<small> — {f.hint}</small>{/if}</span>
                {#if f.type === 'select'}
                  <select value={String(getPath(draft, f.k))} onchange={(e) => onSelect(f, e.currentTarget.value)}>
                    {#each f.options! as [v, label] (v)}<option value={String(v)}>{label}</option>{/each}
                    {#if !f.options!.some((o) => String(o[0]) === String(getPath(draft, f.k)))}
                      <option value={String(getPath(draft, f.k))}>{getPath(draft, f.k)}</option>
                    {/if}
                  </select>
                {:else if f.type === 'number'}
                  <input type="number" step={f.step} value={getPath(draft, f.k)} oninput={(e) => setNum(f.k, e.currentTarget.value)} />
                {:else if f.type === 'password'}
                  <input
                    type="password"
                    autocomplete="new-password"
                    placeholder={saved?.[f.k + '_set'] ? '•••••••• (set)' : 'not set'}
                    value={getPath(draft, f.k) ?? ''}
                    oninput={(e) => setPath(draft, f.k, e.currentTarget.value)}
                  />
                {:else}
                  <input type="text" spellcheck="false" value={getPath(draft, f.k) ?? ''} oninput={(e) => setPath(draft, f.k, e.currentTarget.value)} />
                {/if}
              </label>
            {/if}
          {/each}
          {#each subExtra(s.id) as k (k)}
            {@render auto(`${s.id}.${k}`, title(k))}
          {/each}
        </div>
      {/each}

      {#if section === 'more'}
        <h2>More settings</h2>
        <p class="muted">Settings of the server that have no page of their own here, by their name in app_config.json.</p>
        <div class="form">
          {#each extraKeys as k (k)}
            {@render auto(k, title(k))}
          {:else}
            <div class="muted wide">Nothing else.</div>
          {/each}
        </div>
      {:else if section === 'proxies'}
        <h2>Proxies</h2>
        <div class="stack">
          {#each draft.proxies as p, i (i)}
            <div class="proxy card">
              <input type="text" class="grow" placeholder="host:port or scheme://user:pass@host:port" spellcheck="false" bind:value={p.url} />
              <select class="auto" bind:value={p.type}>
                {#each PROXY_TYPES as t (t)}<option value={t}>{t}</option>{/each}
              </select>
              <input type="text" class="pname" placeholder="name" bind:value={p.name} />
              <label class="check"><input type="checkbox" bind:checked={p.rolling} /> rolling</label>
              <label class="check"><input type="checkbox" bind:checked={p.enabled} /> on</label>
              <button class="icon" aria-label="Remove proxy" onclick={() => draft.proxies.splice(i, 1)}><Icon name="trash" size={15} /></button>
            </div>
          {:else}
            <div class="muted">No proxies configured.</div>
          {/each}
          <div><button onclick={() => draft.proxies.push({ url: '', type: 'http', rolling: false, enabled: true, name: '' })}><Icon name="plus" size={15} /> Add proxy</button></div>
        </div>
      {:else if section === 'sites'}
        <h2>Sites</h2>
        <div class="card">
          <table>
            <thead>
              <tr>
                <th>Site</th><th>Enabled</th><th>Quality (height, 0 = global setting)</th>
                {#each siteExtra as k (k)}<th>{title(k)}</th>{/each}
              </tr>
            </thead>
            <tbody>
              {#each app.sites as s (s.slug)}
                {@const o = draft.site_options[s.slug]}
                {#if o}
                  <tr>
                    <td>{s.name} <span class="muted">[{s.slug}]</span></td>
                    <td><input type="checkbox" bind:checked={o.enabled} aria-label="{s.name} enabled" /></td>
                    <td><input class="q" type="number" min="0" step="1" bind:value={o.quality} aria-label="{s.name} quality" /></td>
                    {#each siteExtra as k (k)}
                      {@const path = `site_options.${s.slug}.${k}`}
                      {@const kind = typeof (o[k] ?? siteSample[k])}
                      <td>
                        {#if kind === 'boolean'}
                          <input type="checkbox" bind:checked={o[k]} aria-label="{s.name} {k}" />
                        {:else if kind === 'number'}
                          <input class="q" type="number" step="any" bind:value={o[k]} aria-label="{s.name} {k}" />
                        {:else if kind === 'string'}
                          <input type="text" spellcheck="false" value={o[k] ?? ''} oninput={(e) => (o[k] = e.currentTarget.value)} aria-label="{s.name} {k}" />
                        {:else}
                          <input
                            type="text"
                            class:invalid={jsonBad[path]}
                            spellcheck="false"
                            title="JSON"
                            value={jsonText[path] ?? JSON.stringify(o[k])}
                            oninput={(e) => setJson(path, e.currentTarget.value)}
                            aria-label="{s.name} {k}"
                          />
                        {/if}
                      </td>
                    {/each}
                  </tr>
                {/if}
              {/each}
            </tbody>
          </table>
        </div>
      {:else if section === 'dash'}
        <h2>This dashboard</h2>
        <p class="muted">Stored in this browser only.</p>
        <div class="form">
          <label class="field">
            <span>Refresh visible thumbnails every</span>
            <select value={String(prefs.refreshSec)} onchange={(e) => ((prefs.refreshSec = +e.currentTarget.value), savePrefs())}>
              <option value="1">1 second</option>
              <option value="2">2 seconds</option>
              <option value="5">5 seconds</option>
              <option value="15">15 seconds</option>
              <option value="60">1 minute</option>
            </select>
          </label>
          <label class="field">
            <span>Theme</span>
            <select value={prefs.theme} onchange={(e) => e.currentTarget.value !== prefs.theme && toggleTheme()}>
              <option value="dark">Dark</option>
              <option value="light">Light</option>
            </select>
          </label>
          <label class="check wide"><input type="checkbox" checked={prefs.notify} onchange={(e) => ((prefs.notify = e.currentTarget.checked), savePrefs())} /> Show a note when a recording starts</label>
        </div>
        <p class="muted">Signed in as <b>{app.user}</b> · server {app.version}</p>
        <div><button onclick={logout}><Icon name="out" size={15} /> Sign out</button></div>
      {:else if section === 'tools'}
        <h2>Tools</h2>
        <div class="stack">
          <div class="card tool">
            <div class="grow">
              <b>Import a Python StreaMonitor list</b>
              <div class="muted">Reads the config.json of the Python version and adds its models.</div>
            </div>
            <label class="filebtn" class:disabled={importing}>
              <input type="file" accept=".json,application/json" onchange={importFile} disabled={importing} />
              <Icon name="down" size={15} /> Choose file
            </label>
          </div>
          <div class="card tool">
            <div class="grow">
              <b>Resync all models</b>
              <div class="muted">Asks every site again for user ids and room data.</div>
            </div>
            <button onclick={() => act('/resync-all')}><Icon name="sync" size={15} /> Resync</button>
          </div>
          <div class="card tool">
            <div class="grow">
              <b>Stop StreaMonitor</b>
              <div class="muted">Ends every recording and closes the program.</div>
            </div>
            <button class="danger" onclick={shutdown}>Shut down</button>
          </div>
        </div>
      {/if}
    {/if}
  </div>

  {#if dirtyKeys.length}
    <div class="savebar">
      <span>{dirtyKeys.length} unsaved change{dirtyKeys.length > 1 ? 's' : ''}</span>
      <span class="grow"></span>
      <button onclick={reset}>Discard</button>
      <button class="primary" disabled={saving} onclick={save}>Save  <kbd>Ctrl S</kbd></button>
    </div>
  {/if}
</div>

<style>
  .settings {
    height: 100%;
    display: grid;
    grid-template-columns: 200px minmax(0, 1fr);
    grid-template-rows: minmax(0, 1fr) auto;
  }
  nav {
    display: flex;
    flex-direction: column;
    gap: 2px;
    padding: 16px 8px;
    border-right: 1px solid var(--line);
    overflow: auto;
  }
  nav button {
    justify-content: flex-start;
    flex: none;
  }
  nav button.on {
    border-color: transparent;
  }
  .pane {
    overflow: auto;
    padding: 16px 20px 40px;
    display: grid;
    gap: 14px;
    align-content: start;
    max-width: 860px;
  }
  h2 {
    font-size: 17px;
  }
  p {
    margin: 0;
  }
  .form {
    display: grid;
    grid-template-columns: repeat(auto-fill, minmax(240px, 1fr));
    gap: 12px 16px;
    align-items: end;
  }
  .wide {
    grid-column: 1 / -1;
  }
  small {
    color: var(--faint);
    font-size: 12px;
  }
  .check span {
    color: var(--text);
  }
  .stack {
    display: grid;
    gap: 8px;
  }
  .proxy {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 8px;
    flex-wrap: wrap;
  }
  .proxy .grow {
    flex: 1 1 260px;
  }
  .auto {
    width: auto;
  }
  .pname {
    width: 120px;
  }
  .q {
    width: 110px;
  }
  .json {
    font-family: ui-monospace, Consolas, monospace;
    font-size: 12.5px;
    resize: vertical;
  }
  .invalid {
    border-color: var(--err);
  }
  .bad {
    color: var(--err);
  }
  .tool {
    display: flex;
    align-items: center;
    gap: 12px;
    padding: 12px;
    flex-wrap: wrap;
  }
  .filebtn {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    height: 34px;
    padding: 0 12px;
    border-radius: 8px;
    border: 1px solid var(--line-2);
    background: var(--bg-3);
    cursor: pointer;
  }
  .filebtn input {
    display: none;
  }
  .filebtn.disabled {
    opacity: 0.5;
  }
  .savebar {
    grid-column: 1 / -1;
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 10px 16px;
    border-top: 1px solid var(--accent-line);
    background: var(--sel-bg);
  }
  kbd {
    font: inherit;
    font-size: 11px;
    opacity: 0.7;
  }
  @media (max-width: 760px) {
    .settings {
      grid-template-columns: minmax(0, 1fr);
      grid-template-rows: auto minmax(0, 1fr) auto;
    }
    nav {
      flex-direction: row;
      border-right: 0;
      border-bottom: 1px solid var(--line);
      padding: 8px;
    }
  }
</style>
