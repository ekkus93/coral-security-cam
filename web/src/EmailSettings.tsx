import { useEffect, useState } from 'react'
import { api, clock, day, message, timezone, type Email, type EmailConfig } from './api'

export function EmailSettings() {
  const [email, setEmail] = useState<Email>()
  const [c, setC] = useState<EmailConfig>()
  const [to, setTo] = useState('')
  const [password, setPassword] = useState('')
  const [changed, setChanged] = useState(false)
  const [busy, setBusy] = useState(false)
  const [note, setNote] = useState<{ text: string; bad?: boolean }>()
  const show = (e: Email) => {
    setEmail(e); setC(e.config); setTo(e.config.to.join(', ')); setPassword(''); setChanged(false)
  }
  useEffect(() => { api<Email>('GET', 'email').then(show, e => setNote({ text: message(e), bad: true })) }, [])
  if (!c || !email) return note ? <p className="error">{note.text}</p> : null
  const set = (change: Partial<EmailConfig>) => { setC({ ...c, ...change }); edited() }
  const edited = () => { setChanged(true); setNote(undefined) }
  const run = async (work: () => Promise<string>) => {
    setBusy(true); setNote(undefined)
    try { setNote({ text: await work() }) } catch (e) { setNote({ text: message(e), bad: true }) }
    setBusy(false)
  }
  const { last_sent, error } = email.status
  return (
    <form className="settings" onSubmit={e => {
      e.preventDefault()
      run(async () => {
        const recipients = to.split(/[\s,;]+/).filter(Boolean)
        show(await api<Email>('PUT', 'email', { ...c, to: recipients, password, timezone }))
        return 'Saved'
      })
    }}>
      <h2>Email alerts</h2>
      <label className="row">Email me when someone arrives
        <input type="checkbox" checked={c.enabled} onChange={e => set({ enabled: e.target.checked })} />
      </label>
      <label className="row">Gmail address to send from
        <input type="email" autoComplete="off" required={c.enabled} value={c.from} onChange={e => set({ from: e.target.value })} />
      </label>
      <label className="row">Gmail app password
        <input type="password" autoComplete="new-password" required={c.enabled && !email.has_password}
          placeholder={email.has_password ? 'Saved. Leave empty to keep it.' : ''}
          value={password} onChange={e => { setPassword(e.target.value); edited() }} />
      </label>
      <p className="quiet">
        Not your normal password. Turn on 2-Step Verification for that Google account, then{' '}
        <a href="https://myaccount.google.com/apppasswords" target="_blank" rel="noreferrer">create an app password</a>.
        It stays on the camera and is never shown again.
      </p>
      <label className="row">Send to
        <input type="text" inputMode="email" autoCapitalize="none" required={c.enabled} value={to} onChange={e => { setTo(e.target.value); edited() }} />
      </label>
      <p className="quiet">Separate several addresses with commas. They receive pictures of the people in the room.</p>
      <label className="row">Also send the first 30 seconds of the clip
        <input type="checkbox" checked={c.clip} onChange={e => set({ clip: e.target.checked })} />
      </label>
      <label className="row">Wait between alerts
        <span><input type="number" required min={0} max={1440} value={Number.isNaN(c.gap) ? '' : c.gap}
          onChange={e => set({ gap: e.target.valueAsNumber })} /> minutes</span>
      </label>
      <p className="quiet">Alerts are only sent while visits are being recorded.</p>
      {error && <p className="error">Last problem: {error}</p>}
      {(last_sent || email.waiting > 0) && <p className="quiet">
        {last_sent ? `Last alert sent ${day(last_sent)}, ${clock(last_sent)}. ` : ''}
        {email.waiting > 0 && `Waiting to be sent: ${email.waiting}.`}
      </p>}
      <div className="actions">
        <button className="primary" disabled={busy}>Save</button>
        <button type="button" disabled={busy || changed || !email.has_password}
          onClick={() => run(async () => { await api('POST', 'email/test'); return 'Test email sent' })}>Send test email</button>
        <p role="status" className={note?.bad ? 'error' : ''}>{busy ? 'One moment…' : note?.text}</p>
      </div>
    </form>
  )
}
