import { useEffect, useState } from 'react'
import { api, message } from './api'
import { useKeptFocus } from './controls'

export function PasswordSettings() {
  const [user, setUser] = useState('')
  const [current, setCurrent] = useState('')
  const [next, setNext] = useState('')
  const [again, setAgain] = useState('')
  const [busy, setBusy] = useState(false)
  const [note, setNote] = useState<{ text: string; bad?: boolean }>()
  const keepFocus = useKeptFocus(busy)
  useEffect(() => { api<{ user: string }>('GET', 'session').then(s => setUser(s.user), () => {}) }, [])
  const field = (label: string, value: string, set: (v: string) => void, autoComplete: string) => (
    <label className="field">{label}
      <input type="password" required autoComplete={autoComplete} value={value} onChange={e => { set(e.target.value); setNote(undefined) }} />
    </label>
  )
  return (
    <form className="settings" onSubmit={async e => {
      e.preventDefault()
      if ([...next].length < 10) return setNote({ text: 'The new password needs at least 10 characters', bad: true })
      if (next !== again) return setNote({ text: "The new passwords don't match", bad: true })
      keepFocus(); setBusy(true); setNote(undefined)
      try {
        await api('PUT', 'password', { current, new: next })
        setCurrent(''); setNext(''); setAgain('')
        setNote({ text: 'Password changed. Your other devices are logged out.' })
      } catch (e) { setNote({ text: message(e), bad: true }) }
      setBusy(false)
    }}>
      {/* success empties the fields, which would take anything typed meanwhile */}
      <fieldset className="lock" disabled={busy}>
        <div className="group">
          <div className="row tall">
            {/* tells password managers which login this is */}
            <input type="text" name="username" autoComplete="username" value={user} readOnly hidden />
            {field('Current password', current, setCurrent, 'current-password')}
            {field('New password', next, setNext, 'new-password')}
            {field('New password again', again, setAgain, 'new-password')}
            <small>At least 10 characters. This changes the login{user && ` for ${user}`} on this website only.</small>
          </div>
        </div>
      </fieldset>
      <div className="actions">
        <button className="primary" disabled={busy}>Change password</button>
        <p role="status" className={note?.bad ? 'error' : ''}>{busy ? 'One moment…' : note?.text}</p>
      </div>
    </form>
  )
}
