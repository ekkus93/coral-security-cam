import back from '@material-symbols/svg-400/rounded/arrow_back.svg?raw'
import find from '@material-symbols/svg-400/rounded/person_search.svg?raw'
import key from '@material-symbols/svg-400/rounded/key.svg?raw'
import mail from '@material-symbols/svg-400/rounded/mail.svg?raw'
import more from '@material-symbols/svg-400/rounded/chevron_right.svg?raw'
import auto from '@material-symbols/svg-400/rounded/brightness_auto.svg?raw'
import check from '@material-symbols/svg-400/rounded/check.svg?raw'
import close from '@material-symbols/svg-400/rounded/close.svg?raw'
import covered from '@material-symbols/svg-400/rounded/visibility_off.svg?raw'
import dark from '@material-symbols/svg-400/rounded/dark_mode.svg?raw'
import del from '@material-symbols/svg-400/rounded/delete.svg?raw'
import disk from '@material-symbols/svg-400/rounded/hard_drive.svg?raw'
import download from '@material-symbols/svg-400/rounded/download.svg?raw'
import heat from '@material-symbols/svg-400/rounded/device_thermostat.svg?raw'
import light from '@material-symbols/svg-400/rounded/light_mode.svg?raw'
import logout from '@material-symbols/svg-400/rounded/logout.svg?raw'
import offline from '@material-symbols/svg-400/rounded/wifi_off.svg?raw'
import pause from '@material-symbols/svg-400/rounded/pause_circle.svg?raw'
import schedule from '@material-symbols/svg-400/rounded/schedule.svg?raw'
import settings from '@material-symbols/svg-400/rounded/tune.svg?raw'
import setup from '@material-symbols/svg-400/rounded/add_home_work.svg?raw'
import watch from '@material-symbols/svg-400/rounded/videocam.svg?raw'

const icons = { auto, back, find, key, mail, more, check, close, covered, dark, delete: del, disk, download, heat, light, logout, offline, pause, schedule, settings, setup, watch }
export type IconName = keyof typeof icons

/** Material Symbols, part of the page so that nothing is loaded from elsewhere. */
export const Icon = ({ name }: { name: IconName }) =>
  <span className="icon" aria-hidden="true" dangerouslySetInnerHTML={{ __html: icons[name] }} />

/** The app's mark: a window at night with one pane lit. */
export const Mark = () => (
  <svg className="mark" viewBox="0 0 48 48" aria-hidden="true">
    <rect width="48" height="48" rx="14" fill="var(--mark)" />
    <g fill="var(--mark-pane)"><rect x="11" y="11" width="12" height="12" rx="4" /><rect x="11" y="25" width="12" height="12" rx="4" /><rect x="25" y="25" width="12" height="12" rx="4" /></g>
    <rect x="25" y="11" width="12" height="12" rx="4" fill="var(--lit)" />
  </svg>
)
