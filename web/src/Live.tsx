import { useEffect, useState } from 'react'
import { Icon, type IconName } from './Icon'
import { people, soon, span, type Pause, type Person, type Status } from './api'

/** Live picture. A new address after each reconnect makes the browser load it again. */
export function LivePicture({ connected = true }: { connected?: boolean }) {
  const [attempt, setAttempt] = useState(0)
  const [failed, setFailed] = useState(false)
  useEffect(() => {
    if (!connected) return
    setFailed(false)
    setAttempt(a => a + 1)
  }, [connected])
  useEffect(() => {
    if (!failed) return
    const t = setTimeout(() => { setFailed(false); setAttempt(a => a + 1) }, 3000)
    return () => clearTimeout(t)
  }, [failed])
  return failed ? <p className="no-picture">No picture</p>
    : <img src={`/api/live.mjpg?${attempt}`} alt="Live view of the room" draggable={false} onError={() => setFailed(true)} />
}

export function Boxes({ people }: { people?: Person[] }) {
  return people?.map((p, i) => {
    const [top, left, bottom, right] = p.bbox
    return <div key={i} className={'box' + (p.ignored ? ' ignored' : '')} style={{
      top: `${top * 100}%`, left: `${left * 100}%`, width: `${(right - left) * 100}%`, height: `${(bottom - top) * 100}%`,
    }}><span>{p.ignored ? 'Ignored' : 'Person'} {Math.round(p.score * 100)}%</span></div>
  })
}

const PAUSES: Record<Pause, [IconName, string]> = {
  setup: ['pause', 'Paused for setup'],
  off: ['pause', 'Recording is off'],
  schedule: ['schedule', 'Outside recording hours'],
  nobody: ['pause', 'Paused, nobody in view'],
  clip_limit: ['check', 'Longest clip reached'],
  daily_limit: ['disk', 'Daily video limit reached'],
  storage: ['disk', "No video: can't use the storage"],
  overload: ['heat', 'Video has gaps: too much to do'],
}

export function Live({ status, connected }: { status?: Status; connected: boolean }) {
  const [now, setNow] = useState(Date.now())
  useEffect(() => { const t = setInterval(() => setNow(Date.now()), 1000); return () => clearInterval(t) }, [])
  const counted = status?.people.filter(p => !p.ignored).length ?? 0
  // whoever is there can't be seen
  const blind = status?.covered ?? null
  const [icon, note]: [IconName | undefined, string] = !status ? [undefined, '']
    : status.recording ? [undefined, 'Recording']
    : status.pause === 'schedule' ? ['schedule', status.starts !== null ? `Starts ${soon(status.starts)}` : PAUSES.schedule[1]]
    : status.pause ? PAUSES[status.pause]
    : blind !== null ? ['covered', 'Covered or too dark']
    : ['check', status.visit !== null ? 'Starting to record' : 'Ready to record']
  return (
    <section aria-label="Live view">
      <div className={'window' + (status?.occupied && blind === null ? ' occupied' : '')}>
        <div className="state">
          <p className="room" role="status">{!status ? 'Connecting…' : blind !== null ? "Can't see the room" : status.occupied ? 'Occupied' : 'Empty'}</p>
          {status && <p className="since">
            {blind === null && status.occupied && counted > 0 && `${people(counted)} in view, `}
            for {span(now - (blind ?? status.since))}
          </p>}
          {status && <p className={'chip' + (status.recording ? ' recording' : '')}>{icon && <Icon name={icon} />}{note}</p>}
        </div>
        <div className="picture">
          <LivePicture connected={connected} />
          <Boxes people={status?.people} />
        </div>
      </div>
      {status && <p className="health">
        <span><Icon name="heat" />Camera at {Math.round(status.temperature)} °C</span>
        <span><Icon name="disk" />{status.free_mb === null ? 'Free space unknown' : `${(status.free_mb / 1024).toFixed(1)} GB free`}</span>
      </p>}
    </section>
  )
}
