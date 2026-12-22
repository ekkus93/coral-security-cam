import { useEffect, useRef, useState, type PointerEvent } from 'react'
import { api, message, timezone, type Settings, type Zone } from './api'
import { Row, Sureness, Switch } from './controls'
import { Icon } from './Icon'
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

export function SettingsPage() {
  const [s, setS] = useState<Settings>()
  const [note, setNote] = useState<{ text: string; bad?: boolean }>()
  useEffect(() => { api<Settings>('GET', 'settings').then(setS, e => setNote({ text: message(e), bad: true })) }, [])
  if (!s) return <p role="status">{note?.text ?? 'Loading…'}</p>
  const set = (change: Partial<Settings>) => { setS({ ...s, ...change }); setNote(undefined) }
  const number = (key: 'empty_after' | 'max_clip' | 'daily_mb' | 'storage_mb', label: string, unit: string, min: number, max: number, help?: string) => (
    <Row label={label} help={help}>
      <input type="number" required min={min} max={max} value={Number.isNaN(s[key]) ? '' : s[key]}
        onChange={e => set({ [key]: e.target.valueAsNumber })} /> <span className="unit">{unit}</span>
    </Row>
  )
  return (
    <form className="settings" onSubmit={async e => {
      e.preventDefault()
      try { setS(await api<Settings>('PUT', 'settings', { ...s, schedule: { ...s.schedule, timezone } })); setNote({ text: 'Saved' }) } catch (e) { setNote({ text: message(e), bad: true }) }
    }}>
      <h2>Recording</h2>
      <div className="group">
        <Row label="Record visits" help="When off, the live view and room status still work.">
          <Switch checked={s.armed} change={armed => set({ armed })} />
        </Row>
        {s.armed && <ScheduleSettings schedule={s.schedule} change={schedule => set({ schedule })} />}
        {number('empty_after', 'A visit ends after nobody is seen for', 'seconds', 5, 3600)}
        {number('max_clip', 'Longest clip per visit', 'seconds', 10, 3600, 'A clip takes about 15 MB per minute.')}
      </div>
      <h2>Storage</h2>
      <div className="group">
        {number('daily_mb', 'Most video to record in 24 hours', 'MB', 0, 100000, "Spares the camera's flash storage. After that, visits get a picture but no clip.")}
        {number('storage_mb', 'Space for visits', 'MB', 100, 100000, 'When it is full, the oldest visits are deleted.')}
      </div>
      <h2>Finding people</h2>
      <div className="group">
        <Sureness value={s.threshold} change={threshold => set({ threshold })} />
        <div className="row tall">
          <div className="text"><span>Ignored areas</span><small>Drag on the picture to mark an area. Anyone whose middle is inside it is ignored, so keep areas small.</small></div>
          <Zones zones={s.ignore} change={ignore => set({ ignore })} />
        </div>
      </div>
      <div className="actions">
        <button className="primary">Save settings</button>
        <p role="status" className={note?.bad ? 'error' : ''}>{note?.text}</p>
      </div>
    </form>
  )
}
