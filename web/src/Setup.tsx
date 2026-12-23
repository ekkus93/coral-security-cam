import { useEffect, useRef, useState } from 'react'
import { ApiError, api, message, people, same, saveSettings, type Settings, type SetupState, type Status, type Zone } from './api'
import { Conflict, Row, Sureness, Switch, useKeptFocus } from './controls'
import { Boxes, LivePicture } from './Live'
import { Zones } from './Settings'

const STEPS = [['idle', 'Aim'], ['learning', 'Leave'], ['done', 'Review'], ['walk', 'Walk']] as const

type Act = (action: object) => Promise<void>
const TIMEOUT = 10_000

function Start({ act }: { act: Act }) {
  const [minutes, setMinutes] = useState(5)
  const [moved, setMoved] = useState(true)
  return (
    <>
      <h1>Set up the camera for this room</h1>
      <p>First point the camera so that it sees the door and the places where people are. Fix it in place, because moving it later means doing this again.</p>
      <div className="picture"><LivePicture /></div>
      <p>Then leave the room empty for a few minutes. The camera notes what it mistakes for people and suggests how to avoid it. Nothing is recorded or emailed meanwhile.</p>
      <div className="group">
        <Row label="Watch the empty room for">
          <select value={minutes} onChange={e => setMinutes(Number(e.target.value))}>
            {[1, 5, 10, 30].map(m => <option key={m} value={m}>{m} {m === 1 ? 'minute' : 'minutes'}</option>)}
          </select>
        </Row>
        <Row label="The camera has moved" help="Forgets the old ignored areas."><Switch checked={moved} change={setMoved} /></Row>
      </div>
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
      <h1>{waiting ? 'Leave the room now' : 'Watching the empty room'}</h1>
      <p className="countdown">{left(waiting ? state.start : state.end)}</p>
      <p>{waiting ? 'until the camera starts watching' : 'to go. Stay out of view until it finishes.'}</p>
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
  const [busy, setBusy] = useState(false)
  /** The settings as they were when the suggestion was shown. */
  const [seen, setSeen] = useState<Settings>()
  const [conflict, setConflict] = useState<Settings>()
  const load = () => api<Settings>('GET', 'settings', undefined, TIMEOUT).then(v => { setSeen(v); setError('') }, e => setError(message(e)))
  useEffect(() => { load() }, [])
  const keepFocus = useKeptFocus(busy)
  const percent = (v: number) => `${Math.round(v * 100)}%`
  const unmarked = seen?.ignore.filter(a => !zones.some(z => same(a, z))) ?? []
  const save = async (base: Settings) => {
    keepFocus(); setBusy(true); setError(''); setConflict(undefined)
    try {
      setSeen(await saveSettings(base, { threshold, ignore: zones }))
      // if the answer to an earlier try got lost, the walk has started already
      if ((await api<SetupState>('GET', 'setup', undefined, TIMEOUT)).phase !== 'walk') await act({ action: 'walk' })
    } catch (e) {
      if (e instanceof ApiError && e.status === 409) {
        try { setConflict(await api<Settings>('GET', 'settings', undefined, TIMEOUT)) } catch (e) { setError(message(e)) }
      } else setError(message(e))
    }
    setBusy(false)
  }
  return (
    <>
      <h1>Suggested settings</h1>
      {suggestion.not_empty && <p className="warning" role="alert">
        It looks as if someone was in the room. The suggestion may hide real people, so it's better to try again with the room empty.
      </p>}
      <p>
        {suggestion.spots === 0 ? 'Nothing looked like a person. '
          : `Things in ${suggestion.spots} ${suggestion.spots === 1 ? 'place' : 'places'} looked like a person, by up to ${percent(suggestion.highest)}. `}
        {zones.length ? 'The marked areas will be ignored. Remove any where people really stand or sit.' : 'No areas need to be ignored.'}
      </p>
      {/* the walk test follows the save, so a later edit would be lost */}
      <fieldset className="lock" disabled={busy}>
        {/* drawing is not a form control, so the fieldset doesn't stop it */}
        <Zones zones={zones} change={z => { if (!busy) setZones(z) }} />
        <p className="quiet">Drag on the picture to add an area.</p>
        {unmarked.length > 0 && <div className="actions">
          <p className="quiet">Saving stops ignoring {unmarked.length === 1 ? 'an area that is' : `${unmarked.length} areas that are`} ignored now.</p>
          <button type="button" onClick={() => setZones([...zones, ...unmarked])}>Keep {unmarked.length === 1 ? 'it' : 'them'}</button>
        </div>}
        <div className="group"><Sureness value={threshold} change={setThreshold} /></div>
      </fieldset>
      {conflict && <Conflict names="how sure to be that it's a person or the ignored areas"
        mine={() => save(conflict)}
        theirs={() => { setThreshold(conflict.threshold); setZones(conflict.ignore); setSeen(conflict); setConflict(undefined) }} />}
      <p role="alert" className="error">{error}</p>
      <div className="actions">
        {seen ? <button className={suggestion.not_empty ? '' : 'primary'} disabled={busy} onClick={() => save(seen)}>Save and test by walking around</button>
          : <button disabled={!error} onClick={load}>{error ? 'Try again' : 'Loading…'}</button>}
        <button className={suggestion.not_empty ? 'primary' : ''} onClick={() => act({ action: 'stop' })}>Start again</button>
      </div>
    </>
  )
}

function Walk({ status, done, busy, error }: { status?: Status; done: () => void; busy: boolean; error: string }) {
  const [dots, setDots] = useState<{ x: number; y: number }[]>([])
  const seen = status?.people.filter(p => !p.ignored) ?? []
  useEffect(() => {
    const now = (status?.people ?? []).filter(p => !p.ignored).map(({ bbox: [top, left, bottom, right] }) => ({ x: (left + right) / 2, y: (top + bottom) / 2 }))
    // one dot per spot is enough
    setDots(old => now.reduce((all, d) => (all.some(o => Math.hypot(o.x - d.x, o.y - d.y) < 0.02) ? all : [...all, d]), old))
  }, [status])
  return (
    <>
      <h1>Walk around the room</h1>
      <p>Go everywhere that matters: the door, the far end, behind furniture. Stand and sit. A dot marks each place where the camera saw you, so gaps show where it can't.</p>
      <div className="picture">
        <LivePicture />
        <Boxes people={status?.people} />
        {dots.map((d, i) => <div key={i} className="dot" style={{ left: `${d.x * 100}%`, top: `${d.y * 100}%` }} />)}
      </div>
      <p role="status">{seen.length ? `${people(seen.length)} in view` : 'Nobody in view'}</p>
      <p className="quiet">If it misses you, lower "How sure to be that it's a person" in Settings or remove an ignored area there. Recording stays paused for up to 10 minutes.</p>
      {/* beside the button, which is far down on a phone */}
      <p role="alert" className="error">{error}</p>
      <div className="actions">
        <button className="primary" disabled={busy} onClick={done}>{busy ? 'Finishing…' : error ? 'Try finishing again' : 'Finish'}</button>
        <button onClick={() => setDots([])}>Clear dots</button>
      </div>
    </>
  )
}

export function SetupPage({ status, finish }: { status?: Status; finish: () => void }) {
  const [state, setState] = useState<SetupState>()
  const [offline, setOffline] = useState('')
  /** Why the last action failed. Stays while the camera is still in the phase it was tried in. */
  const [failed, setFailed] = useState<{ text: string; phase?: SetupState['phase'] }>()
  const [busy, setBusy] = useState(false)
  /** Finish was pressed: leave once the camera says that setup is over. */
  const [leaving, setLeaving] = useState(false)
  const [walkEnded, setWalkEnded] = useState(false)
  // requests are numbered to ignore answers that are older than the one shown
  const sent = useRef(0)
  const shown = useRef(0)
  const phase = state?.phase
  const act: Act = async action => {
    setBusy(true); setFailed(undefined)
    try {
      const s = await api<SetupState>('POST', 'setup', action, TIMEOUT)
      // whatever was asked before this answer is out of date
      shown.current = ++sent.current
      setState(s)
    } catch (e) { setFailed({ text: message(e), phase }) }
    setBusy(false)
  }
  useEffect(() => {
    const load = () => {
      const n = ++sent.current
      api<SetupState>('GET', 'setup', undefined, TIMEOUT).then(s => {
        if (n < shown.current) return
        shown.current = n
        setState(s); setOffline('')
      }, e => { if (n >= shown.current) setOffline(message(e)) })
    }
    load()
    const t = setInterval(load, 3000)
    return () => clearInterval(t)
  }, [])
  useEffect(() => { if (leaving && phase === 'idle') finish() }, [leaving, phase])
  const last = useRef(phase)
  useEffect(() => {
    setFailed(f => (f?.phase === phase ? f : undefined))
    // the camera ends the walk test by itself after 10 minutes
    setWalkEnded(last.current === 'walk' && phase === 'idle')
    if (phase === 'learning' || phase === 'done') setLeaving(false)
    last.current = phase
  }, [phase])
  const error = failed && failed.phase === phase ? failed.text : ''
  return (
    <section className="setup">
      {state && <ol className="steps">
        {STEPS.map(([phase, name]) => <li key={phase} aria-current={phase === state.phase ? 'step' : undefined}>{name}</li>)}
      </ol>}
      <p role="alert" className="error">{(state?.phase !== 'walk' && error) || offline}</p>
      {walkEnded && !leaving && <p role="status">The walk test has ended, so recording is no longer paused.</p>}
      {state?.phase === 'idle' && <Start act={act} />}
      {state?.phase === 'learning' && <Learning state={state} act={act} />}
      {state?.phase === 'done' && <Review state={state} act={act} />}
      {state?.phase === 'walk' && <Walk status={status} busy={busy} error={error} done={() => { setLeaving(true); act({ action: 'stop' }) }} />}
    </section>
  )
}
