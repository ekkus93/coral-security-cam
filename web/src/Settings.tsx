import { useEffect, useRef, useState, useSyncExternalStore, type PointerEvent, type ReactNode } from 'react'
import { ApiError, api, message, same, saveSettings, timezone, type Settings, type Zone } from './api'
import { Conflict, Row, SmallestPerson, Sureness, Switch } from './controls'
import { EmailSettings } from './EmailSettings'
import { Icon, type IconName } from './Icon'
import { PasswordSettings } from './Password'
import { LivePicture } from './Live'
import { ScheduleSettings } from './Schedule'

const percent = (z: Zone) => ({ left: `${z.x * 100}%`, top: `${z.y * 100}%`, width: `${z.w * 100}%`, height: `${z.h * 100}%` })

export function Zones({ zones, change }: { zones: Zone[]; change: (z: Zone[]) => void }) {
  const area = useRef<HTMLDivElement>(null)
  const start = useRef<{ x: number; y: number }>(undefined)
  const [draft, setDraft] = useState<Zone>()
  const at = (e: PointerEvent) => {
    const r = area.current!.getBoundingClientRect()
    const clamp = (v: number) => Math.min(1, Math.max(0, v))
    return { x: clamp((e.clientX - r.left) / r.width), y: clamp((e.clientY - r.top) / r.height) }
  }
  return (
      <div ref={area} className="picture drawable"
        onPointerDown={e => {
          if ((e.target as Element).closest('button')) return
          e.currentTarget.setPointerCapture(e.pointerId)
          start.current = at(e)
        }}
        onPointerMove={e => {
          const a = start.current
          if (!a) return
          const b = at(e)
          setDraft({ x: Math.min(a.x, b.x), y: Math.min(a.y, b.y), w: Math.abs(a.x - b.x), h: Math.abs(a.y - b.y) })
        }}
        onPointerUp={() => {
          if (draft && draft.w > 0.02 && draft.h > 0.02) change([...zones, draft])
          start.current = undefined
          setDraft(undefined)
        }}
        onPointerCancel={() => { start.current = undefined; setDraft(undefined) }}>
        <LivePicture />
        {zones.map((z, i) => (
          <div key={i} className="zone" style={percent(z)}>
            <button type="button" aria-label={`Remove ignored area ${i + 1}`} onClick={() => change(zones.filter((_, j) => j !== i))}><Icon name="close" /></button>
          </div>
        ))}
        {draft && <div className="zone" style={percent(draft)} />}
      </div>
  )
}

type Section = 'recording' | 'storage' | 'people' | 'email' | 'password'
/** What each section saves, so that saving one leaves unsaved changes in the others alone. */
const FIELDS = {
  recording: ['armed', 'schedule', 'empty_after', 'max_clip'],
  storage: ['daily_mb', 'storage_mb'],
  people: ['threshold', 'min_size', 'ignore'],
} as const satisfies Partial<Record<Section, readonly (keyof Settings)[]>>
type Saved = keyof typeof FIELDS

const NAMES: Record<keyof Settings, string> = {
  armed: 'record visits', schedule: 'recording hours', empty_after: 'when a visit ends', max_clip: 'longest clip',
  daily_mb: 'video per 24 hours', storage_mb: 'space for visits',
  threshold: "how sure to be that it's a person", min_size: 'smallest person', ignore: 'ignored areas',
}

/** `saved` is what the edits in `draft` were made to. */
type Edits = { saved: Settings; draft: Settings }
const copy = <K extends keyof Settings>(to: Settings, from: Settings, k: K) => { to[k] = from[k] }
/** Moves to newer settings. Unsaved changes stay, with what they were based on, so that the camera can see a conflict. */
function rebase({ saved, draft }: Edits, now: Settings): Edits {
  const next = { saved: { ...now }, draft: { ...now } }
  for (const f of Object.keys(now) as (keyof Settings)[]) {
    if (same(draft[f], saved[f]) || same(draft[f], now[f])) continue
    copy(next.saved, saved, f)
    copy(next.draft, draft, f)
  }
  return next
}
const wideScreen = matchMedia('(min-width: 60rem)')
const useWide = () => useSyncExternalStore(f => {
  wideScreen.addEventListener('change', f)
  return () => wideScreen.removeEventListener('change', f)
}, () => wideScreen.matches)

/** A list of sections with the open one beside it, or one at a time on small screens. */
export function SettingsPage({ section, open }: { section: string; open: (section: string) => void }) {
  const wide = useWide()
  const [edits, setEdits] = useState<Edits>()
  const [conflict, setConflict] = useState<{ id: Saved; fields: (keyof Settings)[]; now: Settings }>()
  const [busy, setBusy] = useState(false)
  const [note, setNote] = useState<{ text: string; bad?: boolean }>()
  const [email, setEmail] = useState('')
  const heading = useRef<HTMLHeadingElement>(null)
  useEffect(() => {
    let wanted = true
    api<Settings>('GET', 'settings').then(
      v => { if (wanted) setEdits({ saved: v, draft: v }) },
      e => { if (wanted) setNote({ text: message(e), bad: true }) })
    return () => { wanted = false }
  }, [])
  useEffect(() => { setNote(undefined); if (section) heading.current?.focus() }, [section])
  if (!edits) return <><h1>Settings</h1><p role="status">{note?.text ?? 'Loading…'}</p></>
  const { saved, draft: s } = edits

  const unsaved = (id: Saved) => FIELDS[id].some(f => !same(s[f], saved[f]))
  const about = (id: Saved, text: string) => (unsaved(id) ? 'Not saved yet' : text)
  const areas = saved.ignore.length
  const sections: { id: Section; icon: IconName; name: string; about: string }[] = [
    { id: 'recording', icon: 'watch', name: 'Recording', about: about('recording', !saved.armed ? 'Off' : saved.schedule.enabled ? 'Only at certain hours' : 'Visits at any time') },
    { id: 'storage', icon: 'disk', name: 'Storage', about: about('storage', `Up to ${saved.daily_mb} MB of video a day`) },
    { id: 'people', icon: 'find', name: 'Finding people', about: about('people', `${Math.round(saved.threshold * 100)}% sure, ${areas || 'no'} ignored ${areas === 1 ? 'area' : 'areas'}`) },
    { id: 'email', icon: 'mail', name: 'Email alerts', about: email },
    { id: 'password', icon: 'key', name: 'Password', about: 'Change your login password' },
  ]
  const current = sections.find(x => x.id === section) ?? (wide ? sections[0] : undefined)

  const set = (change: Partial<Settings>) => {
    setEdits(e => ({ saved: e!.saved, draft: { ...e!.draft, ...change } }))
    setNote(undefined)
  }
  /** Sends what was changed in one section. Only one save runs at a time, so answers can't arrive out of order. */
  const save = async (id: Saved, seen: Settings) => {
    const changes = Object.fromEntries(FIELDS[id].filter(f => !same(s[f], seen[f])).map(f => [f, s[f]])) as Partial<Settings>
    setBusy(true); setNote(undefined); setConflict(undefined)
    try {
      const now = await saveSettings(seen, changes)
      // what was sent is saved, even if it was edited again while on the way
      setEdits(e => rebase({ saved: { ...e!.saved, ...changes }, draft: e!.draft }, now))
      setNote({ text: 'Saved' })
    } catch (error) {
      let text = message(error)
      if (error instanceof ApiError && error.status === 409) {
        try {
          const now = await api<Settings>('GET', 'settings', undefined, 15_000)
          const fields = (Object.keys(changes) as (keyof Settings)[]).filter(f => !same(now[f], seen[f]) && !same(now[f], changes[f]))
          setEdits(e => rebase({ saved: { ...e!.saved, ...Object.fromEntries(fields.map(f => [f, seen[f]])) }, draft: e!.draft }, now))
          if (fields.length) { setConflict({ id, fields, now }); text = '' }
        } catch (e) { text = message(e) }
      }
      setNote({ text, bad: true })
    }
    setBusy(false)
  }
  const resolve = (keepMine: boolean) => {
    const { id, fields, now } = conflict!
    const newer = Object.fromEntries(fields.map(f => [f, now[f]])) as Partial<Settings>
    setConflict(undefined)
    if (keepMine) {
      // having seen the newer values, mine replace them
      const seen = { ...saved, ...newer }
      setEdits(e => ({ saved: seen, draft: e!.draft }))
      save(id, seen)
    } else {
      setEdits(e => ({ saved: { ...e!.saved, ...newer }, draft: { ...e!.draft, ...newer } }))
      setNote(undefined)
    }
  }
  const number = (key: 'empty_after' | 'max_clip' | 'daily_mb' | 'storage_mb', label: string, unit: string, min: number, max: number, help?: string) => (
    <Row label={label} help={help}>
      <input type="number" required min={min} max={max} value={Number.isNaN(s[key]) ? '' : s[key]}
        onChange={e => set({ [key]: e.target.valueAsNumber })} /> <span className="unit">{unit}</span>
    </Row>
  )
  const form = (id: Saved, rows: ReactNode) => (
    <form className="settings" onSubmit={e => {
      e.preventDefault()
      save(id, saved)
    }}>
      <div className="group">{rows}</div>
      {conflict?.id === id && <Conflict names={conflict.fields.map(f => NAMES[f]).join(', ')} mine={() => resolve(true)} theirs={() => resolve(false)} />}
      <div className="actions">
        <button className="primary" disabled={busy}>{busy ? 'Saving…' : 'Save'}</button>
        <p role="status" className={note?.bad ? 'error' : ''}>{note?.text}</p>
      </div>
    </form>
  )
  return (
    <div className="sections">
      {(wide || !current) && <div>
        <h1>Settings</h1>
        <nav aria-label="Settings" className="group">
          {sections.map(x => (
            <button key={x.id} aria-current={x === current ? 'page' : undefined} onClick={() => open(x.id)}>
              <Icon name={x.icon} /><span className="text"><span>{x.name}</span><small>{x.about}</small></span>
              {!wide && <Icon name="more" />}
            </button>
          ))}
        </nav>
      </div>}
      <div hidden={!current}>
        <div className="heading">
          {!wide && <button className="round" aria-label="Back to settings" onClick={() => open('')}><Icon name="back" /></button>}
          <h2 ref={heading} tabIndex={-1}>{current?.name}</h2>
        </div>
        {current?.id === 'recording' && form('recording', <>
          <Row label="Record visits" help="When off, the live view and room status still work.">
            <Switch checked={s.armed} change={armed => set({ armed })} />
          </Row>
          {s.armed && <ScheduleSettings schedule={s.schedule} change={schedule => set({ schedule })}
            // only while the hours were never set up
            suggest={!saved.schedule.enabled && saved.schedule.timezone === 'UTC' && timezone !== s.schedule.timezone ? timezone : undefined} />}
          {number('empty_after', 'A visit ends after nobody is seen for', 'seconds', 5, 3600)}
          {number('max_clip', 'Longest clip per visit', 'seconds', 10, 3600, 'A clip takes about 15 MB per minute.')}
        </>)}
        {current?.id === 'storage' && form('storage', <>
          {number('daily_mb', 'Most video to record in 24 hours', 'MB', 0, 100000, "Spares the camera's flash storage. After that, visits get a picture but no clip.")}
          {number('storage_mb', 'Space for visits', 'MB', 100, 100000, 'When it is full, the oldest visits are deleted.')}
        </>)}
        {current?.id === 'people' && form('people', <>
          <Sureness value={s.threshold} change={threshold => set({ threshold })} />
          <SmallestPerson value={s.min_size} change={min_size => set({ min_size })} />
          <div className="row tall">
            <div className="text"><span>Ignored areas</span><small>Drag on the picture to mark an area. Anyone whose middle is inside it is ignored, so keep areas small.</small></div>
            <Zones zones={s.ignore} change={ignore => set({ ignore })} />
          </div>
        </>)}
        {/* stays in place, to keep unsaved changes and to describe itself in the list */}
        <div hidden={current?.id !== 'email'}><EmailSettings describe={setEmail} /></div>
        {current?.id === 'password' && <PasswordSettings />}
      </div>
    </div>
  )
}
