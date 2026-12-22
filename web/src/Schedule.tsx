import type { Hours, Schedule } from './api'
import { Row, Switch } from './controls'

const NAMES = ['Monday', 'Tuesday', 'Wednesday', 'Thursday', 'Friday', 'Saturday', 'Sunday']
// UTC is the camera's default, but browsers leave it out of their list
const ZONES = ['UTC', ...Intl.supportedValuesOf('timeZone').filter(z => z !== 'UTC')]
const text = (m: number) => `${String(Math.floor(m / 60)).padStart(2, '0')}:${String(m % 60).padStart(2, '0')}`

/** `suggest` is a time zone to offer, never one to apply by itself. */
export function ScheduleSettings({ schedule, suggest, change }: { schedule: Schedule; suggest?: string; change: (s: Schedule) => void }) {
  const setDay = (i: number, d: Partial<Hours>) =>
    change({ ...schedule, days: schedule.days.map((old, j) => (i === j ? { ...old, ...d } : old)) })
  const time = (i: number, key: 'from' | 'to', label: string) => (
    <input type="time" required aria-label={`${NAMES[i]}, ${label}`} value={text(schedule.days[i]![key])}
      onChange={e => {
        const [h, m] = e.target.value.split(':').map(Number)
        // an incomplete time comes as an empty text
        if (h !== undefined && m !== undefined) setDay(i, { [key]: h * 60 + m })
      }} />
  )
  return (
    <>
      <Row label="Only at certain hours" help="Outside these hours, nothing is recorded or emailed.">
        <Switch checked={schedule.enabled} change={enabled => change({ ...schedule, enabled })} />
      </Row>
      {schedule.enabled && <>
        <Row label="Time zone" help="The recording hours are in this zone, wherever you are.">
          <select value={schedule.timezone} onChange={e => change({ ...schedule, timezone: e.target.value })}>
            {(ZONES.includes(schedule.timezone) ? ZONES : [schedule.timezone, ...ZONES]).map(z => <option key={z}>{z}</option>)}
          </select>
        </Row>
        {suggest && (
          <div className="row">
            <small>This device is in {suggest}.</small>
            <button type="button" className="tonal" onClick={() => change({ ...schedule, timezone: suggest })}>Use this zone</button>
          </div>
        )}
        <fieldset className="hours row tall" aria-label="Recording hours">
          {schedule.days.map((d, i) => (
            <div key={i}>
              <label><input type="checkbox" checked={d.on} onChange={e => setDay(i, { on: e.target.checked })} />{NAMES[i]}</label>
              {d.on ? <>
                {time(i, 'from', 'start')} to {time(i, 'to', 'end')}
                {d.to === d.from ? <span className="quiet">24 hours</span> : d.to < d.from && <span className="quiet">next day</span>}
              </> : <span className="quiet">Not recorded</span>}
            </div>
          ))}
          <div><button type="button" className="tonal" onClick={() => change({ ...schedule, days: schedule.days.map(() => ({ ...schedule.days[0]! })) })}>Copy Monday to every day</button></div>
        </fieldset>
      </>}
    </>
  )
}
