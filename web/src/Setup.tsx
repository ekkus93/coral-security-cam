import { useEffect, useState } from 'react'
import { api, message, people, type Settings, type SetupState, type Status, type Zone } from './api'
import { Boxes, LivePicture } from './Live'
import { Zones } from './Settings'

type Act = (action: object) => Promise<void>

function Start({ act }: { act: Act }) {
  const [minutes, setMinutes] = useState(5)
  const [moved, setMoved] = useState(true)
  return (
    <>
      <h2>Set up the camera for this room</h2>
      <p>First point the camera so that it sees the door and the places where people are. Fix it in place, because moving it later means doing this again.</p>
      <div className="picture"><LivePicture /></div>
      <p>Then leave the room empty for a few minutes. The camera notes what it mistakes for people and suggests how to avoid it. Nothing is recorded or emailed meanwhile.</p>
      <label className="row">Watch the empty room for
        <select value={minutes} onChange={e => setMinutes(Number(e.target.value))}>
          {[1, 5, 10, 30].map(m => <option key={m} value={m}>{m} {m === 1 ? 'minute' : 'minutes'}</option>)}
        </select>
      </label>
      <label className="row">The camera has moved: forget the old ignored areas
        <input type="checkbox" checked={moved} onChange={e => setMoved(e.target.checked)} />
      </label>
      <div className="actions">
        <button className="primary" onClick={() => act({ action: 'learn', minutes, keep: !moved })}>Start, I'm leaving the room</button>
      </div>
      <p className="quiet">You have 30 seconds to get out of view.</p>
    </>
  )
}

function Learning({ state, act }: { state: Extract<SetupState, { phase: 'learning' }>; act: Act }) {
  const [now, setNow] = useState(Date.now())
  useEffect(() => { const t = setInterval(() => setNow(Date.now()), 500); return () => clearInterval(t) }, [])
  const left = (until: number) => {
    const s = Math.max(0, Math.ceil((until - now) / 1000))
    return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, '0')}`
  }
  const waiting = now < state.start
  return (
    <>
      <h2>{waiting ? 'Leave the room now' : 'Watching the empty room'}</h2>
      <p>{waiting ? `Starts in ${left(state.start)}` : `${left(state.end)} left`}</p>
      {!waiting && <progress aria-label="Progress" max={state.end - state.start} value={now - state.start} />}
      <p className="quiet">You can close this page and come back later. The camera carries on by itself.</p>
      <div className="actions"><button onClick={() => act({ action: 'stop' })}>Cancel</button></div>
    </>
  )
}

function Review({ state, act }: { state: Extract<SetupState, { phase: 'done' }>; act: Act }) {
  const { suggestion } = state
  const [threshold, setThreshold] = useState(suggestion.threshold)
  const [zones, setZones] = useState<Zone[]>(suggestion.ignore)
  const [error, setError] = useState('')
  const percent = (v: number) => `${Math.round(v * 100)}%`
  return (
    <>
      <h2>Suggested settings</h2>
      {suggestion.not_empty && <p className="warning" role="alert">
        It looks as if someone was in the room. The suggestion may hide real people, so it's better to try again with the room empty.
      </p>}
      <p>
        {suggestion.spots === 0 ? 'Nothing looked like a person. '
          : `Things in ${suggestion.spots} ${suggestion.spots === 1 ? 'place' : 'places'} looked like a person, by up to ${percent(suggestion.highest)}. `}
        {zones.length ? 'The marked areas will be ignored. Remove any where people really stand or sit.' : 'No areas need to be ignored.'}
      </p>
      <Zones zones={zones} change={setZones} />
      <label className="row">How sure to be that it's a person
        <span><input type="range" min={0.1} max={0.95} step={0.05} value={threshold} onChange={e => setThreshold(e.target.valueAsNumber)} /> {percent(threshold)}</span>
      </label>
      <p role="alert" className="error">{error}</p>
      <div className="actions">
        <button className={suggestion.not_empty ? '' : 'primary'} onClick={async () => {
          try {
            const now = await api<Settings>('GET', 'settings')
            await api('PUT', 'settings', { ...now, threshold, ignore: zones })
            await act({ action: 'walk' })
          } catch (e) { setError(message(e)) }
        }}>Save and test by walking around</button>
        <button className={suggestion.not_empty ? 'primary' : ''} onClick={() => act({ action: 'stop' })}>Start again</button>
      </div>
    </>
  )
}

function Walk({ status, done }: { status?: Status; done: () => void }) {
  const [dots, setDots] = useState<{ x: number; y: number }[]>([])
  const seen = status?.people.filter(p => !p.ignored) ?? []
  useEffect(() => {
    const now = (status?.people ?? []).filter(p => !p.ignored).map(({ bbox: [top, left, bottom, right] }) => ({ x: (left + right) / 2, y: (top + bottom) / 2 }))
    // one dot per spot is enough
    setDots(old => now.reduce((all, d) => (all.some(o => Math.hypot(o.x - d.x, o.y - d.y) < 0.02) ? all : [...all, d]), old))
  }, [status])
  return (
    <>
      <h2>Walk around the room</h2>
      <p>Go everywhere that matters: the door, the far end, behind furniture. Stand and sit. A dot marks each place where the camera saw you, so gaps show where it can't.</p>
      <div className="picture">
        <LivePicture />
        <Boxes people={status?.people} />
        {dots.map((d, i) => <div key={i} className="dot" style={{ left: `${d.x * 100}%`, top: `${d.y * 100}%` }} />)}
      </div>
      <p role="status">{seen.length ? `${people(seen.length)} in view` : 'Nobody in view'}</p>
      <p className="quiet">If it misses you, lower "How sure to be that it's a person" in Settings or remove an ignored area there. Recording stays paused for up to 10 minutes.</p>
      <div className="actions">
        <button className="primary" onClick={done}>Finish</button>
        <button onClick={() => setDots([])}>Clear dots</button>
      </div>
    </>
  )
}

export function SetupPage({ status, finish }: { status?: Status; finish: () => void }) {
  const [state, setState] = useState<SetupState>()
  const [error, setError] = useState('')
  const act: Act = async action => {
    try { setState(await api<SetupState>('POST', 'setup', action)); setError('') } catch (e) { setError(message(e)) }
  }
  useEffect(() => {
    const load = () => api<SetupState>('GET', 'setup').then(s => {
      setState(s); setError('')
    }, e => setError(message(e)))
    load()
    const t = setInterval(load, 3000)
    return () => clearInterval(t)
  }, [])
  return (
    <section className="setup">
      <p role="alert" className="error">{error}</p>
      {state?.phase === 'idle' && <Start act={act} />}
      {state?.phase === 'learning' && <Learning state={state} act={act} />}
      {state?.phase === 'done' && <Review state={state} act={act} />}
      {state?.phase === 'walk' && <Walk status={status} done={() => act({ action: 'stop' }).then(finish)} />}
    </section>
  )
}
