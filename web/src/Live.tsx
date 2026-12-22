import { useEffect, useState } from 'react'
import { people, soon, span, type Person, type Status } from './api'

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

export function Live({ status, connected }: { status?: Status; connected: boolean }) {
  const [now, setNow] = useState(Date.now())
  useEffect(() => { const t = setInterval(() => setNow(Date.now()), 1000); return () => clearInterval(t) }, [])
  const counted = status?.people.filter(p => !p.ignored).length ?? 0
  return (
    <section aria-label="Live view">
      <div className={'state' + (status?.occupied ? ' occupied' : '')}>
        <p className="room" role="status">{!status ? 'Connecting…' : status.occupied ? 'Occupied' : 'Empty'}</p>
        {status && <p>
          {status.occupied && counted > 0 && `${people(counted)} in view, `}
          for {span(now - status.since)}
        </p>}
        {status && <p className={status.recording ? 'recording' : 'quiet'}>
          {status.recording ? 'Recording' : status.paused ? 'Recording paused for setup' : status.armed ? 'Ready to record' : status.starts ? `Recording starts ${soon(status.starts)}` : 'Recording is off'}
        </p>}
      </div>
      <div className="picture">
        <LivePicture connected={connected} />
        <Boxes people={status?.people} />
      </div>
      {status && <p className="quiet">Camera {Math.round(status.temperature)} °C, {(status.free_mb / 1024).toFixed(1)} GB free</p>}
    </section>
  )
}
