import { S, type Bot, type Site } from './types'

export function bytes(n: number): string {
  if (!n) return '0 B'
  const u = ['B', 'KB', 'MB', 'GB', 'TB', 'PB']
  const i = Math.min(u.length - 1, Math.floor(Math.log(n) / Math.log(1024)))
  const v = n / 1024 ** i
  return `${v >= 100 || i === 0 ? v.toFixed(0) : v.toFixed(1)} ${u[i]}`
}

export function duration(sec: number): string {
  sec = Math.max(0, Math.floor(sec))
  const h = Math.floor(sec / 3600)
  const m = Math.floor((sec % 3600) / 60)
  const s = sec % 60
  const p = (x: number) => String(x).padStart(2, '0')
  return h ? `${h}:${p(m)}:${p(s)}` : `${m}:${p(s)}`
}

export function ago(ms: number, now = Date.now()): string {
  const s = Math.max(0, Math.floor((now - ms) / 1000))
  if (s < 60) return `${s}s`
  if (s < 3600) return `${Math.floor(s / 60)}m`
  if (s < 86400) return `${Math.floor(s / 3600)}h ${Math.floor((s % 3600) / 60)}m`
  return `${Math.floor(s / 86400)}d`
}

export function clock(ms: number): string {
  const d = new Date(ms)
  const p = (x: number) => String(x).padStart(2, '0')
  return `${p(d.getHours())}:${p(d.getMinutes())}:${p(d.getSeconds())}`
}

/** Tone of a status: picks the colour. */
export type Tone = 'rec' | 'live' | 'private' | 'off' | 'idle' | 'err'

export function tone(b: Pick<Bot, 'status' | 'recording'>): Tone {
  if (b.recording) return 'rec'
  switch (b.status) {
    case S.Public:
    case S.Online:
      return 'live'
    case S.Private:
    case S.Restricted:
      return 'private'
    case S.Offline:
    case S.LongOffline:
      return 'off'
    case S.NotRunning:
    case S.Unknown:
      return 'idle'
    default:
      return 'err'
  }
}

export function toneOfLabel(label: string): Tone {
  switch (label) {
    case 'Public':
    case 'Online':
      return 'live'
    case 'Private':
    case 'Restricted':
      return 'private'
    case 'Offline':
    case 'Long Offline':
      return 'off'
    case 'Paused':
    case 'Unknown':
      return 'idle'
    default:
      return 'err'
  }
}

/** Order of the default sort: what is happening now comes first. */
export function rank(b: Bot): number {
  if (b.recording) return 0
  switch (b.status) {
    case S.Public:
      return 1
    case S.Online:
      return 2
    case S.Private:
    case S.Restricted:
      return 3
    case S.Error:
    case S.ConnectionError:
    case S.RateLimit:
    case S.Cloudflare:
      return 4
    case S.Offline:
      return 5
    case S.LongOffline:
      return 6
    case S.NotRunning:
      return 7
    default:
      return 8
  }
}

export const isLive = (b: Bot) => b.status === S.Public || b.status === S.Online
export const isError = (b: Bot) => tone(b) === 'err'

export function hex(color: number): string {
  return '#' + (color & 0xffffff).toString(16).padStart(6, '0')
}

export function siteColor(sites: Site[], slug: string): string {
  const s = sites.find((x) => x.slug === slug)
  if (s && s.color) return hex(s.color)
  // a stable colour for a site the server gave none for
  let h = 0
  for (let i = 0; i < slug.length; i++) h = (h * 31 + slug.charCodeAt(i)) % 360
  return `hsl(${h} 55% 45%)`
}

export function cmp(a: string, b: string): number {
  return a < b ? -1 : a > b ? 1 : 0
}

export function clone<T>(v: T): T {
  return JSON.parse(JSON.stringify(v))
}

export function getPath(o: any, path: string): any {
  return path.split('.').reduce((v, k) => (v == null ? v : v[k]), o)
}

export function setPath(o: any, path: string, value: unknown) {
  const keys = path.split('.')
  const last = keys.pop()!
  let cur = o
  for (const k of keys) cur = cur[k] ??= {}
  cur[last] = value
}
