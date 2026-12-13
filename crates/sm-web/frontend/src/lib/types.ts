// Shapes sent by sm-web (see src/ws.rs and sm-core's BotState).

export interface RecordingStats {
  bytesWritten: number
  segmentsRecorded: number
  stallsDetected: number
  restartsPerformed: number
  currentSpeed: number
  recordingWidth: number
  recordingHeight: number
  durationSec: number
  currentFile: string
}

export interface Bot {
  id: string
  username: string
  siteName: string
  siteSlug: string
  status: number
  statusText: string
  prevStatus: number
  running: boolean
  recording: boolean
  quitting: boolean
  mobile: boolean
  gender: number
  country: string
  websiteUrl: string
  previewUrl: string
  groupName: string
  roomId: string
  consecutiveErrors: number
  fileCount: number
  totalBytes: number
  currentFile: string
  lastStatusChangeMs: number
  recordingStats: RecordingStats
  useProxy: boolean
  lastError: string
  lastHttpCode: number
  previewVersion: number
}

export interface Site {
  name: string
  slug: string
  color: number
}

export interface Group {
  name: string
  members: { site: string; username: string }[]
  linkRecording: boolean
  linkStatus: boolean
  state: {
    running: boolean
    recording: boolean
    activePairingIdx?: number
    activeUsername: string
    activeSite: string
    activeStatus: string
    activeMobile?: boolean
    pairings?: { site: string; username: string; status: string; mobile: boolean }[]
  }
}

export interface Disk {
  totalBytes: number
  freeBytes: number
  downloadDirBytes: number
  fileCount: number
}

export interface LogLine {
  level: string
  target: string
  message: string
  ts_ms: number
  n: number
}

export const S = {
  Unknown: 1,
  NotRunning: 2,
  Error: 3,
  ConnectionError: 4,
  Online: 100,
  Public: 200,
  NotExist: 400,
  Private: 403,
  Offline: 404,
  LongOffline: 410,
  RateLimit: 429,
  Deleted: 444,
  Cloudflare: 503,
  Restricted: 1403,
} as const
