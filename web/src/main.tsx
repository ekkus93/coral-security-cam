import { StrictMode, useEffect, useState } from 'react'
import { createRoot } from 'react-dom/client'
import { ApiError, api, message, onLoggedOut, type Status } from './api'
import { Live } from './Live'
import { EmailSettings } from './EmailSettings'
import { SetupPage } from './Setup'
import { SettingsPage } from './Settings'
import { ThemeChoice } from './Theme'
import { Visits } from './Visits'
import './style.css'

function Login({ done }: { done: () => void }) {
  const [user, setUser] = useState('')
  const [password, setPassword] = useState('')
  const [error, setError] = useState('')
  const [busy, setBusy] = useState(false)
  return (
    <form className="login" onSubmit={async e => {
      e.preventDefault()
      setBusy(true); setError('')
      try { await api('POST', 'login', { user, password }); done() } catch (e) { setError(message(e)) }
      setBusy(false)
    }}>
      <h1>Room camera</h1>
      <label htmlFor="user">User name</label>
      <input id="user" autoComplete="username" autoCapitalize="none" spellCheck={false} autoFocus required
        value={user} onChange={e => setUser(e.target.value)} />
      <label htmlFor="password">Password</label>
      <input id="password" type="password" autoComplete="current-password" required
        value={password} onChange={e => setPassword(e.target.value)} />
      <button className="primary" disabled={busy}>{busy ? 'Checking…' : 'Log in'}</button>
      <p role="alert" className="error">{error}</p>
      <ThemeChoice />
    </form>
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
  return (
    <>
      <header>
        <h1>Room camera</h1>
        <nav>
          <button aria-current={page === 'watch' ? 'page' : undefined} onClick={() => setPage('watch')}>Watch</button>
          <button aria-current={page === 'settings' ? 'page' : undefined} onClick={() => setPage('settings')}>Settings</button>
          <button aria-current={page === 'setup' ? 'page' : undefined} onClick={() => setPage('setup')}>Set up</button>
          <button onClick={() => api('POST', 'logout').then(() => location.reload(), e => alert(message(e)))}>Log out</button>
          <ThemeChoice />
        </nav>
      </header>
      {!connected && <p role="alert" className="banner">Connection to the camera lost. Trying again…</p>}
      {page === 'watch'
        ? <main className="watch"><Live status={status} connected={connected} /><Visits refresh={`${status?.recording}`} /></main>
        : page === 'setup' ? <main><SetupPage status={status} finish={() => setPage('watch')} /></main>
        : <main><SettingsPage /><EmailSettings /></main>}
    </>
  )
}

function App() {
  const [state, setState] = useState<'loading' | 'in' | 'out' | 'offline'>('loading')
  const check = () => api('GET', 'session').then(() => setState('in'), e => setState(e instanceof ApiError && e.status === 401 ? 'out' : 'offline'))
  useEffect(() => { onLoggedOut(() => setState('out')); check() }, [])
  if (state === 'loading') return null
  if (state === 'offline') return <main><p>Can't reach the camera.</p><button onClick={check}>Try again</button></main>
  return state === 'in' ? <Camera /> : <Login done={() => setState('in')} />
}

createRoot(document.getElementById('root')!).render(<StrictMode><App /></StrictMode>)
