import { useCallback, useEffect, useRef, useState } from 'react'
import { api, clock, day, message, people, span, type Visit } from './api'

function Player({ visit, close, deleted }: { visit: Visit; close: () => void; deleted: () => void }) {
  const dialog = useRef<HTMLDialogElement>(null)
  const [error, setError] = useState('')
  useEffect(() => { dialog.current?.showModal() }, [])
  const base = `/api/visits/${visit.id}`
  const name = new Date(visit.id).toISOString().slice(0, 19).replaceAll(':', '-')
  return (
    <dialog ref={dialog} onClose={close} aria-labelledby="visit-title">
      <h2 id="visit-title">{day(visit.id)}, {clock(visit.id)}</h2>
      {visit.clip_seconds
        ? <video src={`${base}/clip.mp4`} poster={`${base}/snapshot.jpg`} controls autoPlay muted playsInline
            onError={() => setError("This browser can't play the clip. Try downloading it.")} />
        : <img src={`${base}/snapshot.jpg`} alt="Snapshot of the visit" />}
      <p>
        {people(visit.people)}, {visit.end ? span(visit.end - visit.id) : 'still here'}
        {visit.clip_seconds ? `. Clip: ${span(visit.clip_seconds * 1000)}` : visit.end ? '. No clip.' : '. The clip appears when the visit ends.'}
      </p>
      <p role="alert" className="error">{error}</p>
      <div className="actions">
        {visit.clip_seconds && <a className="button" href={`${base}/clip.mp4`} download={`visit-${name}.mp4`}>Download clip</a>}
        {visit.end && <button className="danger" onClick={async () => {
          if (!confirm('Delete this visit and its clip?')) return
          try { await api('DELETE', `visits/${visit.id}`); deleted() } catch (e) { setError(message(e)) }
        }}>Delete</button>}
        <button onClick={() => dialog.current?.close()}>Close</button>
      </div>
    </dialog>
  )
}

export function Visits({ refresh }: { refresh: string }) {
  const [visits, setVisits] = useState<Visit[]>()
  const [open, setOpen] = useState<number>()
  const [error, setError] = useState('')
  const load = useCallback(() => {
    api<Visit[]>('GET', 'visits').then(v => { setVisits(v); setError('') }, e => setError(message(e)))
  }, [])
  // the clip is finished a few seconds after the visit
  useEffect(() => { load(); const t = setInterval(load, 10_000); return () => clearInterval(t) }, [load, refresh])
  const chosen = visits?.find(v => v.id === open)
  const days = Map.groupBy(visits ?? [], v => day(v.id))
  return (
    <section aria-label="Visits" className="visits">
      <h2>Visits</h2>
      <p role="alert" className="error">{error}</p>
      {visits?.length === 0 && <p className="quiet">Nobody has been seen yet. Visits appear here with a picture and a clip.</p>}
      {[...days].map(([name, list]) => (
        <div key={name}>
          <h3>{name}</h3>
          <ul>
            {list.map(v => (
              <li key={v.id}>
                <button onClick={() => setOpen(v.id)}>
                  <img src={`/api/visits/${v.id}/snapshot.jpg`} alt="" loading="lazy" />
                  <span>
                    <strong>{clock(v.id)}{v.end && clock(v.end) !== clock(v.id) ? `–${clock(v.end)}` : ''}</strong>
                    <span>{people(v.people)}, {v.end ? span(v.end - v.id) : 'still here'}</span>
                  </span>
                </button>
              </li>
            ))}
          </ul>
        </div>
      ))}
      {chosen && <Player key={chosen.id} visit={chosen} close={() => setOpen(undefined)} deleted={() => { setOpen(undefined); load() }} />}
    </section>
  )
}
