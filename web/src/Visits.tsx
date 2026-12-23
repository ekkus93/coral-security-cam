import { useCallback, useEffect, useRef, useState } from 'react'
import { Icon } from './Icon'
import { ApiError, api, clock, day, message, people, span, type Visit } from './api'
import { newest } from './newest'

function Player({ visit, close, deleted }: { visit: Visit; close: () => void; deleted: () => void }) {
  const dialog = useRef<HTMLDialogElement>(null)
  const [error, setError] = useState('')
  const [asking, setAsking] = useState(false)
  useEffect(() => { dialog.current?.showModal() }, [])
  const base = `/api/visits/${visit.id}`
  const name = new Date(visit.start).toISOString().slice(0, 19).replaceAll(':', '-')
  return (
    <dialog ref={dialog} onClose={close} aria-labelledby="visit-title">
      <div className="heading">
        <h2 id="visit-title">{day(visit.start)}, {clock(visit.start)}</h2>
        <button className="round" aria-label="Close" onClick={() => dialog.current?.close()}><Icon name="close" /></button>
      </div>
      {visit.clip_seconds !== null
        ? <video src={`${base}/clip.mp4`} poster={`${base}/snapshot.jpg`} controls autoPlay muted playsInline
            onError={() => setError("This browser can't play the clip. Try downloading it.")} />
        : <img src={`${base}/snapshot.jpg`} alt="Snapshot of the visit" />}
      <p>
        {people(visit.people)}, {visit.end !== null ? span(visit.end - visit.start) : 'still here'}
        {visit.clip_seconds !== null ? `. Clip: ${span(visit.clip_seconds * 1000)}` : visit.end === null ? '. If there is a clip, it appears after the visit.' : visit.saving ? '. The clip is still being saved.' : '. No clip.'}
      </p>
      <p role="alert" className="error">{error}</p>
      {asking ? (
        <div className="actions">
          <p>Delete this visit and its clip for good?</p>
          <button className="danger" autoFocus onClick={async () => {
            try { await api('DELETE', `visits/${visit.id}`); deleted() } catch (e) { setError(message(e)); setAsking(false) }
          }}>Delete visit</button>
          <button onClick={() => setAsking(false)}>Keep it</button>
        </div>
      ) : (
        <div className="actions">
          {visit.clip_seconds !== null && <a className="button tonal" href={`${base}/clip.mp4`} download={`visit-${name}.mp4`}><Icon name="download" />Download clip</a>}
          {visit.end !== null && !visit.saving && <button onClick={() => setAsking(true)}><Icon name="delete" />Delete</button>}
        </div>
      )}
    </dialog>
  )
}

export function Visits({ refresh }: { refresh?: number }) {
  const [visits, setVisits] = useState<Visit[]>()
  const [open, setOpen] = useState<number>()
  const [error, setError] = useState('')
  const [replies] = useState(newest)
  const retried = useRef(false)
  const load = useCallback(() => {
    const current = replies.ask()
    // gives up after a minute, so that a lost request can't hold back the timer for ever
    api<Visit[]>('GET', 'visits', undefined, 60_000).then(v => { if (current()) { setVisits(v); setError(''); retried.current = false } }, e => {
      if (!current()) return
      const refused = e instanceof ApiError && e.status === 401
      // the login page follows
      if (refused && !e.obsolete) return
      // the list may be old, so asks again at once, but only once until a reply succeeds
      if (refused && !retried.current) { retried.current = true; load() } else setError(message(e))
    })
  }, [replies])
  // `refresh` changes with the list and asks at once; the timer is for a lost connection
  // and waits for a slow reply, which a new request would make too old
  useEffect(() => {
    load()
    const t = setInterval(() => { if (!replies.pending()) load() }, 10_000)
    return () => clearInterval(t)
  }, [load, replies, refresh])
  useEffect(() => replies.forget, [replies])
  const chosen = visits?.find(v => v.id === open)
  const days = Map.groupBy(visits ?? [], v => day(v.start))
  return (
    <section aria-label="Visits" className="visits">
      <h2>Visits</h2>
      <p role="alert" className="error">{error}</p>
      {visits?.length === 0 && <p className="quiet">Nobody has been seen yet. Visits appear here with a picture and a clip.</p>}
      {[...days].map(([name, list]) => (
        <div key={name}>
          <h3>{name}</h3>
          <ul className="group">
            {list.map(v => (
              <li key={v.id}>
                <button onClick={() => setOpen(v.id)}>
                  <img src={`/api/visits/${v.id}/snapshot.jpg`} alt="" loading="lazy" />
                  <span>
                    <strong>{clock(v.start)}{v.end !== null && clock(v.end) !== clock(v.start) ? `–${clock(v.end)}` : ''}</strong>
                    <span>{people(v.people)}, {v.end === null ? 'still here' : span(v.end - v.start) + (v.saving ? ', saving the clip…' : '')}</span>
                  </span>
                </button>
              </li>
            ))}
          </ul>
        </div>
      ))}
      {chosen && <Player key={chosen.id} visit={chosen} close={() => setOpen(undefined)} deleted={() => {
        setOpen(undefined)
        setVisits(visits => visits?.filter(v => v.id !== chosen.id))
        // asking again also makes any reply still on its way too old
        load()
      }} />}
    </section>
  )
}
