export type Person = { score: number; bbox: [number, number, number, number]; ignored: boolean }
export type Pause = 'setup' | 'off' | 'schedule' | 'nobody' | 'clip_limit' | 'daily_limit' | 'storage' | 'overload'
export type Status = {
  occupied: boolean; since: number; people: Person[]
  /** Since when the picture shows nothing, as if the lens was covered or without light. */
  covered: number | null
  /** The running visit, which can go on without video. */
  visit: number | null
  /** Video is being saved right now; if not, `pause` says why. */
  recording: boolean; pause: Pause | null; starts: number | null
  /** Changes whenever the list of visits does. */
  visits: number
  temperature: number; free_mb: number | null
}
/** `id` never changes and is never used again; `start` is when it began, in ms since 1970. */
export type Visit = { id: number; start: number; end: number | null; people: number; clip_seconds: number | null; saving: boolean; key: number }
export type Zone = { x: number; y: number; w: number; h: number }
/** Minutes since midnight. `to` before `from` ends the next day. */
export type Hours = { on: boolean; from: number; to: number }
export type Schedule = { enabled: boolean; days: Hours[]; timezone: string }
export type Settings = {
  armed: boolean; schedule: Schedule; threshold: number; ignore: Zone[]; min_size: number; empty_after: number; max_clip: number; daily_mb: number; storage_mb: number
}

export type EmailConfig = {
  enabled: boolean; from: string; to: string[]; clip: boolean; more: boolean; covered: boolean; gap: number; timezone: string; password?: string
}
export type Email = {
  /** Goes back with an edit, so that an old copy can't undo newer changes. */
  revision: number
  /** False until settings are saved for the first time. */
  saved: boolean
  config: EmailConfig; has_password: boolean; waiting: number
  status: { last_sent: number | null; error: string | null }
}

export type SetupState =
  | { phase: 'idle' }
  | { phase: 'learning'; start: number; end: number; checks: number }
  | { phase: 'done'; suggestion: { threshold: number; ignore: Zone[]; spots: number; highest: number; not_empty: boolean } }
  | { phase: 'walk'; end: number }

export class ApiError extends Error {
  /** `obsolete`: refused, but not because of the login there is now. */
  constructor(readonly status: number, message: string, readonly obsolete = false) { super(message) }
}

let loggedOut = () => {}
/** Called whenever the camera says the session is over. */
export const onLoggedOut = (f: () => void) => { loggedOut = f }

/** Grows with every login and whenever the session ends. */
let session = 0
/** Gives a function that tells whether no session has started or ended since. */
export function sameSession() {
  const mine = session
  return () => mine === session
}

const unreachable = "Can't reach the camera"

// The session counter can't see a login in another tab, so requests are numbered in the order they start.
let sent = 0
/** The latest started request that the camera is known to have let in. */
let accepted = 0
/**
 * For a request made without `api`, like the event stream: call this when it
 * starts, and what it returns when the camera has answered it.
 */
export function started() {
  const n = ++sent
  return () => { accepted = Math.max(accepted, n) }
}

/** The question whether the login still holds, while it is out. */
let asking: { n: number; current: () => boolean; answer: Promise<unknown> } | undefined
/**
 * Fails if the camera says no, or nothing. Refusals of one session share one
 * question, but only one asked after the refused request: an older answer says
 * nothing about it.
 */
function confirmLogin(refused: number) {
  if (asking?.current() && asking.n > refused) return asking.answer
  const current = sameSession()
  const answer: Promise<unknown> = api('GET', 'session', undefined, 15_000).finally(() => { if (asking?.answer === answer) asking = undefined })
  // `api` has just numbered the question
  asking = { n: sent, current, answer }
  return answer
}

/** `timeout` in ms gives up on an answer that doesn't come. */
export async function api<T = void>(method: string, path: string, body?: unknown, timeout?: number): Promise<T> {
  const current = sameSession()
  const n = ++sent
  let res: Response
  try {
    res = await fetch('/api/' + path, {
      method,
      headers: body === undefined ? undefined : { 'Content-Type': 'application/json' },
      body: body === undefined ? undefined : JSON.stringify(body),
      signal: timeout === undefined ? undefined : AbortSignal.timeout(timeout),
    })
  } catch {
    throw new ApiError(0, unreachable)
  }
  // the camera keeps the login when the password changes, so only these two count
  if (res.ok && (path === 'login' || path === 'logout')) session++
  if (res.ok && path !== 'login') accepted = Math.max(accepted, n)
  if (!res.ok) {
    if (res.status === 401 && path !== 'login') {
      // A late refusal of an earlier session says nothing about this one. One that a later request
      // has got past, as after a login in another tab, says nothing either.
      if (path === 'session' && current() && n > accepted) { session++; loggedOut() }
      else {
        // another tab may have logged in again, which replaces the cookie of all tabs: ask first.
        // The answer to that question is newer than anything seen so far.
        if (path !== 'session' && current()) await confirmLogin(n)
        throw new ApiError(401, "That didn't go through. Please try again.", true)
      }
    }
    const text = await res.text()
    let message = text
    try { message = (JSON.parse(text) as { error: string }).error } catch { /* plain text */ }
    throw new ApiError(res.status, message || `Error ${res.status}`)
  }
  if (res.status === 204) return undefined as T
  try { return await res.json() as T } catch { throw new ApiError(0, unreachable) }
}

export const same = (a: unknown, b: unknown) => JSON.stringify(a) === JSON.stringify(b)

/** Changes only these settings. The camera refuses if one of them is no longer as `seen`. */
export function saveSettings(seen: Settings, changes: Partial<Settings>) {
  const base = Object.fromEntries((Object.keys(changes) as (keyof Settings)[]).map(k => [k, seen[k]]))
  return api<Settings>('PUT', 'settings', { base, changes }, 15_000)
}

export const message = (e: unknown) => (e instanceof Error ? e.message : String(e))
export const clock = (ms: number) => new Date(ms).toLocaleTimeString([], { hour: 'numeric', minute: '2-digit' })
export function day(ms: number) {
  const d = new Date(ms), today = new Date(), yesterday = new Date()
  yesterday.setDate(today.getDate() - 1)
  if (d.toDateString() === today.toDateString()) return 'Today'
  if (d.toDateString() === yesterday.toDateString()) return 'Yesterday'
  return d.toLocaleDateString([], { weekday: 'long', month: 'long', day: 'numeric' })
}
export function span(ms: number) {
  const s = Math.max(0, Math.round(ms / 1000))
  if (s < 60) return `${s} s`
  if (s < 3600) return `${Math.floor(s / 60)} min`
  return `${Math.floor(s / 3600)} h ${Math.floor((s % 3600) / 60)} min`
}
export const timezone = Intl.DateTimeFormat().resolvedOptions().timeZone
/** "6:00 PM" today, "Monday 6:00 PM" otherwise. */
export const soon = (ms: number) =>
  (new Date(ms).toDateString() === new Date().toDateString() ? '' : new Date(ms).toLocaleDateString([], { weekday: 'long' }) + ' ') + clock(ms)
export const people = (n: number) => (n === 1 ? '1 person' : `${n} people`)
