import { useEffect, useState } from 'react'
import { Row, Switch, useKeptFocus, ZoneRow } from './controls'
import { api, clock, day, message, timezone, type Email, type EmailConfig } from './api'

export function EmailSettings({ describe }: { describe: (text: string) => void }) {
  const [email, setEmail] = useState<Email>()
  const [c, setC] = useState<EmailConfig>()
  const [to, setTo] = useState('')
  const [password, setPassword] = useState('')
  const [changed, setChanged] = useState(false)
  const [busy, setBusy] = useState(false)
  const [note, setNote] = useState<{ text: string; bad?: boolean }>()
  const keepFocus = useKeptFocus(busy)
  const show = (e: Email) => {
    // the first time, start with the zone of this device
    setEmail(e); setC(e.saved ? e.config : { ...e.config, timezone }); setTo(e.config.to.join(', ')); setPassword(''); setChanged(false)
  }
  useEffect(() => { api<Email>('GET', 'email').then(show, e => setNote({ text: message(e), bad: true })) }, [])
  const about = changed ? 'Not saved yet' : email ? (email.status.error ? 'Last alert failed' : email.config.enabled ? 'On' : 'Off') : ''
  useEffect(() => describe(about), [describe, about])
  if (!c || !email) return note ? <p className="error">{note.text}</p> : null
  const set = (change: Partial<EmailConfig>) => { setC({ ...c, ...change }); edited() }
  const edited = () => { setChanged(true); setNote(undefined) }
  const run = async (work: () => Promise<string>) => {
    keepFocus(); setBusy(true); setNote(undefined)
    try { setNote({ text: await work() }) } catch (e) { setNote({ text: message(e), bad: true }) }
    setBusy(false)
  }
  const { last_sent, error } = email.status
  return (
    <form className="settings" onSubmit={e => {
      e.preventDefault()
      run(async () => {
        const recipients = to.split(/[\s,;]+/).filter(Boolean)
        show(await api<Email>('PUT', 'email', { revision: email.revision, config: { ...c, to: recipients, password } }))
        return 'Saved'
      })
    }}>
      {/* the answer to a save replaces every field, so they can't be edited meanwhile */}
      <fieldset className="lock" disabled={busy}>
        <div className="group">
          <Row label="Email me when someone arrives" help="Only while visits are being recorded.">
            <Switch checked={c.enabled} change={enabled => set({ enabled })} />
          </Row>
          <div className="row tall">
            <label className="field">Gmail address to send from
              <input type="email" autoComplete="off" required={c.enabled} value={c.from} onChange={e => set({ from: e.target.value })} />
            </label>
            <label className="field">Gmail app password
              <input type="password" autoComplete="new-password" required={c.enabled && !email.has_password}
                placeholder={email.has_password ? 'Saved. Leave empty to keep it.' : ''}
                value={password} onChange={e => { setPassword(e.target.value); edited() }} />
            </label>
            <small>
              Not your normal password. Turn on 2-Step Verification for that Google account, then{' '}
              <a href="https://myaccount.google.com/apppasswords" target="_blank" rel="noreferrer">create an app password</a>.
              It stays on the camera and is never shown again.
            </small>
            <label className="field">Send to
              <input type="text" inputMode="email" autoCapitalize="none" required={c.enabled} value={to} onChange={e => { setTo(e.target.value); edited() }} />
            </label>
            <small>Separate several addresses with commas. They receive pictures of the people in the room.</small>
          </div>
          <Row label="Also send the first 30 seconds of the clip"><Switch checked={c.clip} change={clip => set({ clip })} /></Row>
          <Row label="Also when another person comes in" help="Sent when more people than before stay in view for 10 seconds.">
            <Switch checked={c.more} change={more => set({ more })} />
          </Row>
          <Row label="Also when the camera can't see the room" help="Sent when it has been covered, or the room too dark, for 5 minutes while visits are being recorded.">
            <Switch checked={c.covered} change={covered => set({ covered })} />
          </Row>
          <Row label="Wait between alerts" help="Counts from one visit to the next. Another person coming in is always reported.">
            <input type="number" required min={0} max={1440} value={Number.isNaN(c.gap) ? '' : c.gap}
              onChange={e => set({ gap: e.target.valueAsNumber })} /> <span className="unit">minutes</span>
          </Row>
          <ZoneRow help="For the times in emails." zone={c.timezone} change={timezone => set({ timezone })} />
        </div>
      </fieldset>
      {error && <p className="error">Last problem: {error}</p>}
      {(last_sent !== null || email.waiting > 0) && <p className="quiet">
        {last_sent !== null ? `Last alert sent ${day(last_sent)}, ${clock(last_sent)}. ` : ''}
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
