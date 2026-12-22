import { StrictMode, useEffect, useState } from 'react'
import { createRoot } from 'react-dom/client'
import { ApiError, api, message, onLoggedOut, type Status } from './api'
import { Live } from './Live'
import { EmailSettings } from './EmailSettings'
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
      <div className="panes" aria-hidden="true"><i /><i /><i /><i /></div>
      <ThemeButton />
    </div>
  )
}

function Camera() {
  const [page, setPage] = useState<'watch' | 'settings' | 'setup'>('watch')
  const [status, setStatus] = useState<Status>()
  const [connected, setConnected] = useState(true)
  useEffect(() => {
    const source = new EventSource('/api/events')
    source.onmessage = e => { setStatus(JSON.parse(e.data)); setConnected(true) }
    source.onerror = () => {
      setConnected(false)
      // finds out whether the session has ended
      api('GET', 'session').catch(() => {})
    }
    return () => source.close()
  }, [])
  const go = (to: typeof page, icon: IconName, label: string) => (
    <button className="destination" aria-current={page === to ? 'page' : undefined} onClick={() => setPage(to)}>
      <span className="pill"><Icon name={icon} /></span>{label}
    </button>
  )
  return (
    <div className="app">
      <header>
        <Mark />
        <span className="title">Room camera</span>
        <ThemeButton />
        <button className="destination" onClick={() => api('POST', 'logout').then(() => location.reload(), e => alert(message(e)))}>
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
        {page === 'watch' ? <div className="watch"><Live status={status} connected={connected} /><Visits refresh={`${status?.recording}`} /></div>
          : page === 'setup' ? <SetupPage status={status} finish={() => setPage('watch')} />
          : <><h1>Settings</h1><SettingsPage /><EmailSettings /></>}
      </main>
    </div>
  )
}

function App() {
  const [state, setState] = useState<'loading' | 'in' | 'out' | 'offline'>('loading')
  const check = () => api('GET', 'session').then(() => setState('in'), e => setState(e instanceof ApiError && e.status === 401 ? 'out' : 'offline'))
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
