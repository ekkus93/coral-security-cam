import { StrictMode, useEffect, useState } from 'react'
import { createRoot } from 'react-dom/client'
import { ApiError, api, message, onLoggedOut, sameSession, started, type Status } from './api'
import { Live } from './Live'
import { SetupPage } from './Setup'
import { SettingsPage } from './Settings'
import { Icon, Mark, type IconName } from './Icon'
import { ThemeButton } from './Theme'
import { Visits } from './Visits'
import './style.css'

function Login({ done }: { done: () => void }) {
  const [user, setUser] = useState('')
  const [password, setPassword] = useState('')
  const [error, setError] = useState('')
  const [busy, setBusy] = useState(false)
  return (
    <div className="welcome">
      <form className="login" onSubmit={async e => {
        e.preventDefault()
        setBusy(true); setError('')
        try { await api('POST', 'login', { user, password }); done() } catch (e) { setError(message(e)) }
        setBusy(false)
      }}>
        <Mark />
        <h1>Room camera</h1>
        <p className="quiet">Log in to see the room.</p>
        <label className="field">User name
          <input autoComplete="username" autoCapitalize="none" spellCheck={false} autoFocus required
            value={user} onChange={e => setUser(e.target.value)} />
        </label>
        <label className="field">Password
          <input type="password" autoComplete="current-password" required
            value={password} onChange={e => setPassword(e.target.value)} />
        </label>
        <p role="alert" className="error">{error}</p>
        <button className="primary" disabled={busy}>{busy ? 'Checking…' : 'Log in'}</button>
      </form>
      <ThemeButton />
    </div>
  )
}

/** The open page is kept in the address, so that Back and reloading work. */
const visit = (address: string) => { location.hash = address }
function useAddress() {
  const read = () => (/^#(settings|setup)\b/.test(location.hash) ? location.hash.slice(1) : 'watch')
  const [address, setAddress] = useState(read)
  useEffect(() => {
    const changed = () => { setAddress(read()); scrollTo(0, 0) }
    addEventListener('hashchange', changed)
    return () => removeEventListener('hashchange', changed)
  }, [])
  return address
}

function Camera() {
  const [page, section = ''] = useAddress().split('/')
  const [status, setStatus] = useState<Status>()
  const [connected, setConnected] = useState(true)
  useEffect(() => {
    let source: EventSource
    let again: ReturnType<typeof setTimeout> | undefined
    const open = () => {
      // a message shows that the camera let the stream in
      let letIn = started()
      source = new EventSource('/api/events')
      source.onmessage = e => { letIn(); setStatus(JSON.parse(e.data)); setConnected(true) }
      source.onerror = () => {
        setConnected(false)
        // finds out whether the session has ended
        api('GET', 'session').catch(() => {})
        // the browser connects again later, so after that question
        letIn = started()
        // but not after a refusal, which may have been for a cookie that another tab has replaced
        if (source.readyState !== EventSource.CLOSED) return
        source.close()
        again = setTimeout(open, 3000)
      }
    }
    open()
    return () => { clearTimeout(again); source.close() }
  }, [])
  const go = (to: string, icon: IconName, label: string) => (
    <button className="destination" aria-current={page === to ? 'page' : undefined} onClick={() => visit(to)}>
      <span className="pill"><Icon name={icon} /></span>{label}
    </button>
  )
  return (
    <div className="app">
      <header>
        <Mark />
        <span className="title">Room camera</span>
        <ThemeButton />
        <button className="destination" onClick={() => {
          // a failure that arrives after another login or logout no longer matters
          const current = sameSession()
          api('POST', 'logout').then(() => location.reload(), e => { if (current()) alert(message(e)) })
        }}>
          <span className="pill"><Icon name="logout" /></span>Log out
        </button>
      </header>
      <nav aria-label="Pages">
        {go('watch', 'watch', 'Watch')}
        {go('settings', 'settings', 'Settings')}
        {go('setup', 'setup', 'Set up')}
      </nav>
      <main>
        {!connected && <p role="alert" className="notice"><Icon name="offline" />Connection to the camera lost. Trying again…</p>}
        {connected && status && status.covered !== null && page !== 'settings' && <p role="alert" className="notice"><Icon name="covered" />
          The camera is covered, or the room is too dark. It can't notice people until it sees the room again.
        </p>}
        {page === 'watch' ? <div className="watch"><Live status={status} connected={connected} /><Visits refresh={status?.visits} /></div>
          : page === 'setup' ? <SetupPage status={status} finish={() => visit('watch')} />
          : <SettingsPage section={section} open={s => visit(s ? `settings/${s}` : 'settings')} />}
      </main>
    </div>
  )
}

function App() {
  const [state, setState] = useState<'loading' | 'in' | 'out' | 'offline'>('loading')
  const check = () => {
    // an answer that arrives after a login or a logout is out of date
    const current = sameSession()
    api('GET', 'session').then(() => { if (current()) setState('in') }, e => {
      if (!current()) return
      const refused = e instanceof ApiError && e.status === 401
      // a later request has been let in
      if (refused && e.obsolete) setState('in')
      // a failure can't undo what another check has found meanwhile
      else setState(was => (refused ? 'out' : was === 'in' ? was : 'offline'))
    })
  }
  useEffect(() => { onLoggedOut(() => setState('out')); check() }, [])
  if (state === 'loading') return null
  if (state === 'offline') return (
    <div className="welcome"><div className="login">
      <Mark /><h1>Can't reach the camera</h1>
      <p className="quiet">Check that it has power and that this device is on the same network.</p>
      <button className="primary" onClick={check}>Try again</button>
    </div></div>
  )
  return state === 'in' ? <Camera /> : <Login done={() => setState('in')} />
}

createRoot(document.getElementById('root')!).render(<StrictMode><App /></StrictMode>)
