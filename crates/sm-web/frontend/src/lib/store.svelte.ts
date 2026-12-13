// App state, REST helper and the WebSocket that keeps the state live.
//
// Bots live in a plain Map (no deep reactivity: 1000+ proxied objects are
// what made the old dashboard slow). A change replaces the bot object and
// bumps `app.rev` at most once per frame; views derive from `app.rev`.

import type { Bot, Disk, Group, LogLine, Site } from './types'

export const app = $state({
  authed: null as boolean | null,
  user: '',
  version: '',
  connected: false,
  loaded: false,
  rev: 0,
  logRev: 0,
  sites: [] as Site[],
  groups: [] as Group[],
  disk: null as Disk | null,
})

/** A coarse clock for "5m ago" labels. */
export const time = $state({ now: Date.now() })
setInterval(() => (time.now = Date.now()), 5000)

export const bots = new Map<string, Bot>()
export const logs: LogLine[] = []
const MAX_LOGS = 3000
let logSeq = 0

export interface Toast {
  id: number
  kind: 'ok' | 'err' | 'info'
  text: string
}
export const toasts = $state<Toast[]>([])
let toastSeq = 0
export function toast(text: string, kind: Toast['kind'] = 'ok', ms = 3500) {
  const id = ++toastSeq
  toasts.push({ id, kind, text })
  if (toasts.length > 5) toasts.shift()
  setTimeout(() => {
    const i = toasts.findIndex((t) => t.id === id)
    if (i >= 0) toasts.splice(i, 1)
  }, ms)
}

// ── preferences (this browser only) ─────────────────────────────────
const PREFS_KEY = 'sm_prefs'
const defaults = {
  view: 'grid' as 'grid' | 'list',
  tile: 220,
  sort: 'smart',
  status: 'all',
  site: '',
  refreshSec: 2,
  notify: true,
  theme: 'dark' as 'dark' | 'light',
}
function loadPrefs() {
  try {
    return { ...defaults, ...JSON.parse(localStorage.getItem(PREFS_KEY) ?? '{}') }
  } catch {
    return { ...defaults }
  }
}
export const prefs = $state(loadPrefs())
export function savePrefs() {
  try {
    localStorage.setItem(PREFS_KEY, JSON.stringify(prefs))
  } catch {
    /* private mode */
  }
}
export function applyTheme() {
  const light = prefs.theme === 'light'
  document.documentElement.dataset.theme = light ? 'light' : 'dark'
  document.querySelector('meta[name=theme-color]')?.setAttribute('content', light ? '#f4f5f8' : '#0b0d12')
}
export function toggleTheme() {
  prefs.theme = prefs.theme === 'light' ? 'dark' : 'light'
  savePrefs()
  applyTheme()
}

// ── REST ────────────────────────────────────────────────────────────
let token: string | null = null
try {
  token = localStorage.getItem('sm_token')
} catch {
  /* private mode */
}

export function tokenQuery(prefix = '?'): string {
  return token ? `${prefix}token=${encodeURIComponent(token)}` : ''
}

function setToken(t: string | null) {
  token = t
  try {
    if (t) localStorage.setItem('sm_token', t)
    else localStorage.removeItem('sm_token')
  } catch {
    /* private mode */
  }
}

export async function api<T = any>(path: string, method = 'GET', body?: unknown): Promise<T> {
  const headers: Record<string, string> = {}
  if (token) headers.Authorization = `Bearer ${token}`
  let payload: BodyInit | undefined
  if (typeof body === 'string') {
    payload = body
    headers['Content-Type'] = 'text/plain'
  } else if (body !== undefined) {
    payload = JSON.stringify(body)
    headers['Content-Type'] = 'application/json'
  }
  const res = await fetch(`/api${path}`, { method, headers, body: payload, credentials: 'same-origin' })
  if (res.status === 401 && !path.startsWith('/auth/login')) {
    setToken(null)
    app.authed = false
    closeSocket()
    throw new Error('Login required')
  }
  const data = await res.json().catch(() => ({}))
  if (!res.ok) throw new Error(data.error || data.message || `HTTP ${res.status}`)
  return data as T
}

/** Runs an API call and shows the result as a toast. */
export async function act(path: string, method = 'POST', body?: unknown, okText?: string): Promise<any> {
  try {
    const r = await api(path, method, body)
    const text = okText ?? r?.message
    if (text) toast(text, r?.success === false ? 'err' : 'ok')
    return r
  } catch (e) {
    toast((e as Error).message, 'err', 6000)
    return null
  }
}

export const modelPath = (b: { username: string; siteSlug: string }) =>
  `/models/${encodeURIComponent(b.username)}/${encodeURIComponent(b.siteSlug)}`

export function previewUrl(b: Bot, width: number, version = b.previewVersion): string {
  return `/api/preview/${encodeURIComponent(b.username)}/${encodeURIComponent(b.siteSlug)}?w=${width}&v=${version}${tokenQuery('&')}`
}
export function streamUrl(b: Bot): string {
  return `/api/stream/${encodeURIComponent(b.username)}/${encodeURIComponent(b.siteSlug)}?fps=30${tokenQuery('&')}`
}

export async function checkAuth() {
  try {
    const r = await api('/auth/check')
    app.user = r.username ?? ''
    app.authed = true
    openSocket()
  } catch {
    app.authed = false
  }
}

export async function login(username: string, password: string) {
  const r = await api('/auth/login', 'POST', { username, password })
  setToken(r.token)
  app.user = r.username ?? username
  app.authed = true
  openSocket()
}

export async function logout() {
  try {
    await api('/auth/logout', 'POST')
  } catch {
    /* already out */
  }
  setToken(null)
  closeSocket()
  bots.clear()
  app.authed = false
}

// ── WebSocket ───────────────────────────────────────────────────────
let ws: WebSocket | null = null
let retry = 0
let retryTimer: ReturnType<typeof setTimeout> | undefined
let wantSocket = false
let bumpQueued = false
let logBumpQueued = false

function bump() {
  if (bumpQueued) return
  bumpQueued = true
  requestAnimationFrame(() => {
    bumpQueued = false
    app.rev++
  })
}

function pushLogs(lines: Omit<LogLine, 'n'>[]) {
  for (const l of lines) logs.push({ ...l, n: ++logSeq })
  if (logs.length > MAX_LOGS) logs.splice(0, logs.length - MAX_LOGS)
  if (logBumpQueued) return
  logBumpQueued = true
  requestAnimationFrame(() => {
    logBumpQueued = false
    app.logRev++
  })
}

// Several recordings starting together make one note, not a pile.
let started: string[] = []
let startedTimer: ReturnType<typeof setTimeout> | undefined
function notifyRecording(id: string) {
  const b = bots.get(id)
  if (!prefs.notify) return
  started.push(b ? `${b.username} [${b.siteSlug}]` : id)
  startedTimer ??= setTimeout(() => {
    const more = started.length - 2
    toast(`Recording started: ${started.slice(0, 2).join(', ')}${more > 0 ? ` and ${more} more` : ''}`, 'info')
    started = []
    startedTimer = undefined
  }, 1500)
}

function onMessage(ev: MessageEvent) {
  const m = JSON.parse(ev.data)
  switch (m.t) {
    case 'hello':
      app.version = m.version
      app.user = m.user
      app.sites = m.sites
      break
    case 'snap':
      bots.clear()
      for (const b of m.bots as Bot[]) bots.set(b.id, b)
      app.groups = m.groups ?? []
      app.loaded = true
      bump()
      break
    case 'diff':
      for (const patch of m.up as Partial<Bot>[]) {
        const old = bots.get(patch.id!)
        // a new object, so a tile sees that its bot changed
        bots.set(patch.id!, old ? { ...old, ...patch } : (patch as Bot))
      }
      for (const id of m.rm as string[]) bots.delete(id)
      bump()
      break
    case 'groups':
      app.groups = m.groups
      break
    case 'log':
      pushLogs(m.lines)
      break
    case 'disk':
      app.disk = m
      break
    case 'ev':
      for (const e of m.events) if (e.type === 'recordingStarted') notifyRecording(e.id)
      break
  }
}

export function openSocket() {
  wantSocket = true
  if (ws && ws.readyState <= WebSocket.OPEN) return
  clearTimeout(retryTimer)
  const proto = location.protocol === 'https:' ? 'wss:' : 'ws:'
  const sock = new WebSocket(`${proto}//${location.host}/api/ws${tokenQuery()}`)
  ws = sock
  sock.onopen = () => {
    retry = 0
    app.connected = true
    // the log view starts with what the server remembers
    if (!logs.length) api('/logs?format=json&max=500').then(pushLogs).catch(() => {})
  }
  sock.onmessage = onMessage
  sock.onclose = () => {
    if (ws !== sock) return
    ws = null
    app.connected = false
    if (!wantSocket) return
    const wait = Math.min(15000, 500 * 2 ** retry++)
    retryTimer = setTimeout(async () => {
      // a refused upgrade does not say why: ask the REST API
      try {
        await api('/auth/check')
        openSocket()
      } catch (e) {
        if (app.authed !== false) openSocket()
      }
    }, wait)
  }
  sock.onerror = () => sock.close()
}

export function closeSocket() {
  wantSocket = false
  clearTimeout(retryTimer)
  ws?.close()
  ws = null
  app.connected = false
}

// The tab was asleep: reconnect at once instead of waiting for the backoff.
document.addEventListener('visibilitychange', () => {
  if (!document.hidden && wantSocket && !ws) {
    retry = 0
    openSocket()
  }
})
