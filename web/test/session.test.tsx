import { act, fireEvent, screen } from '@testing-library/react'
import type { Root } from 'react-dom/client'
import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest'
import type { Visit } from '../src/api'
import { server, type Request } from './server'

// the app mounts itself, so its root is noted here to take it down again
const roots: Root[] = []
vi.mock('react-dom/client', async original => {
  const real = await original<typeof import('react-dom/client')>()
  return { ...real, createRoot: (e: Element) => { const r = real.createRoot(e); roots.push(r); return r } }
})

/** Stands in for the event stream, which jsdom lacks. */
class Events {
  static CLOSED = 2
  static open: Events[] = []
  readyState = 0
  onmessage: ((e: { data: string }) => void) | null = null
  onerror: (() => void) | null = null
  constructor() { Events.open.push(this) }
  close() { Events.open = Events.open.filter(e => e !== this) }
}

const visit: Visit = { id: 17, start: Date.parse('2026-05-04T11:00:00Z'), end: Date.parse('2026-05-04T11:02:00Z'), people: 1, clip_seconds: 30, saving: false, key: 0 }

let requests: Request[]
const reload = vi.fn()
const alert = vi.fn()
beforeEach(async () => {
  requests = server()
  Events.open = []
  vi.stubGlobal('EventSource', Events)
  vi.stubGlobal('matchMedia', () => ({ matches: false, addEventListener() {}, removeEventListener() {} }))
  vi.stubGlobal('location', { hash: '', reload })
  vi.stubGlobal('scrollTo', () => {})
  vi.stubGlobal('alert', alert)
  document.body.innerHTML = '<div id="root"></div>'
  // a fresh app for every test
  vi.resetModules()
  await act(() => import('../src/main'))
})
afterEach(async () => {
  await act(async () => roots.splice(0).forEach(r => r.unmount()))
  reload.mockClear()
  alert.mockClear()
  vi.unstubAllGlobals()
})

const then = (f: () => void) => act(async () => f())
/** Requests to this address, oldest first. */
const to = (path: string) => requests.filter(r => r.path === `/api/${path}`)
const last = (path: string) => to(path).at(-1)!
const succeed = (r: Request, body?: unknown) => then(() => r.reply(body, body === undefined ? 204 : 200))
const refuse = (r: Request) => then(() => r.reply({ error: 'Please log in' }, 401))
const click = (name: string) => then(() => fireEvent.click(screen.getByRole('button', { name })))
/** Which of the app's screens is up. */
const page = () => screen.queryByRole('button', { name: /Log out/ }) ? 'in'
  : screen.queryByRole('button', { name: 'Log in' }) ? 'out'
  : screen.queryByRole('button', { name: 'Try again' }) ? 'offline' : 'loading'
const rows = () => document.querySelectorAll('li img').length
const events = () => Events.open.at(-1)!

async function logIn() {
  await then(() => fireEvent.submit(document.querySelector('form')!))
  await succeed(last('login'))
  expect(page()).toBe('in')
}
async function start() {
  await succeed(last('session'), { user: 'someone' })
  expect(page()).toBe('in')
}
/** A request is refused, and so is the question whether the session still holds. */
async function end(path = 'visits') {
  await refuse(last(path))
  await refuse(last('session'))
}
/** The stream drops and the camera says that the session is over. */
async function expire() {
  await then(() => events().onerror!())
  await refuse(last('session'))
  expect(page()).toBe('out')
}

test('a refusal of the current session leads to the login', async () => {
  await start()
  await end()
  expect(page()).toBe('out')
})

test('another tab logging out and in again does not sign this one out', async () => {
  await start()
  // sent with the old cookie, which the other tab has replaced by now
  await refuse(last('visits'))
  await succeed(last('session'), { user: 'someone' })
  expect(page()).toBe('in')
  await succeed(last('visits'), [visit])
  expect(rows()).toBe(1)
})

test('if the question fails on the network, the reconnect finds out later', async () => {
  await start()
  await refuse(last('visits'))
  await then(() => last('session').fail())
  expect(page()).toBe('in')
  await expire()
})

test('so does one found out when the event stream reconnects, also after a new login', async () => {
  await start()
  await then(() => events().onerror!())
  await succeed(last('session'), { user: 'someone' })
  expect(page()).toBe('in')
  await expire()
  expect(Events.open).toEqual([])
  await logIn()
  await expire()
})

test('refusals from before a new login change nothing', async () => {
  await start()
  const old = last('visits')
  await then(() => events().onerror!())
  const oldCheck = last('session')
  await expire()
  await logIn()
  await succeed(last('visits'), [visit])
  await refuse(old)
  await refuse(oldCheck)
  expect(page()).toBe('in')
  expect(rows()).toBe(1)
  // the stream reconnects, and the camera still knows the session
  await then(() => events().onerror!())
  await succeed(last('session'), { user: 'someone' })
  await then(() => events().onmessage!({ data: JSON.stringify({ people: [], visits: 2, since: 0, temperature: 40, free_mb: 1 }) }))
  await succeed(last('visits'), [visit])
  expect(page()).toBe('in')
  expect(rows()).toBe(1)
})

test('a refusal that arrives while the login is on its way does not undo it', async () => {
  await start()
  const old = last('visits')
  await expire()
  await then(() => fireEvent.submit(document.querySelector('form')!))
  await refuse(old)
  await succeed(last('login'))
  expect(page()).toBe('in')
})

test('a wrong password leaves the login page and says why', async () => {
  await refuse(last('session'))
  await then(() => fireEvent.submit(document.querySelector('form')!))
  await then(() => last('login').reply({ error: 'Wrong user name or password' }, 401))
  expect(page()).toBe('out')
  expect(screen.getByRole('alert').textContent).toBe('Wrong user name or password')
})

describe.each([
  ['succeeds', (r: Request) => succeed(r, { user: 'someone' })],
  ['is refused', refuse],
  ['fails', (r: Request) => then(() => r.fail())],
])('a session check that %s late', (_, answer) => {
  /** Two checks are out at once. */
  async function twice() {
    await then(() => last('session').fail())
    await click('Try again')
    await click('Try again')
    return to('session').slice(-2) as [Request, Request]
  }

  test('does not undo a new login', async () => {
    const [a, b] = await twice()
    await refuse(b)
    await logIn()
    await answer(a)
    expect(page()).toBe('in')
  })

  test('does not undo the end of its session', async () => {
    const [a, b] = await twice()
    await succeed(b, { user: 'someone' })
    await end()
    await answer(a)
    expect(page()).toBe('out')
  })
})

test('after logging out, late refusals are left to the reload', async () => {
  await start()
  await click('Log out')
  await succeed(last('logout'))
  expect(reload).toHaveBeenCalled()
  const asked = requests.length
  await refuse(last('visits'))
  // only the list is asked for again, not whether the session holds
  expect(requests.slice(asked).map(r => r.path)).toEqual(['/api/visits'])
  expect(page()).toBe('in')
})

test('a failed logout says so', async () => {
  await start()
  await click('Log out')
  await then(() => last('logout').fail())
  expect(alert).toHaveBeenCalledWith("Can't reach the camera")
})

test('a logout that is refused late, after a new login, says nothing', async () => {
  await start()
  await click('Log out')
  const old = last('logout')
  await expire()
  await logIn()
  await refuse(old)
  expect(alert).not.toHaveBeenCalled()
  expect(page()).toBe('in')
})

const settings = {
  armed: false, schedule: { enabled: false, days: [], timezone: 'UTC' }, threshold: 0.5, ignore: [], min_size: 0.1,
  empty_after: 30, max_clip: 60, daily_mb: 500, storage_mb: 2000,
}
describe.each([
  ['#settings/recording', 'settings'], ['#settings/email', 'email'], ['#setup', 'setup'],
])('the page %s, refused though the session holds,', (hash, path) => {
  test('does not ask to log in', async () => {
    location.hash = hash
    await start()
    await then(() => dispatchEvent(new Event('hashchange')))
    // the email form comes after the settings
    if (path === 'email') await succeed(last('settings'), settings)
    await refuse(last(path))
    await succeed(last('session'), { user: 'someone' })
    expect(page()).toBe('in')
    expect(document.querySelector('main')!.textContent).toContain("That didn't go through")
    expect(document.querySelector('main')!.textContent).not.toContain('Please log in')
  })
})

test('a deletion refused though the session holds can be tried again', async () => {
  HTMLDialogElement.prototype.showModal = function () { this.open = true }
  await start()
  await succeed(last('visits'), [visit])
  await then(() => fireEvent.click(document.querySelector('li button')!))
  await click('Delete')
  await click('Delete visit')
  await refuse(last('visits/17'))
  await succeed(last('session'), { user: 'someone' })
  expect(screen.getByRole('dialog').querySelector('.error')!.textContent).toBe("That didn't go through. Please try again.")
})

/** What the camera sends when the list of visits has changed. */
const news = () => then(() => events().onmessage!({ data: JSON.stringify({ occupied: false, people: [], visits: 2, since: 0, temperature: 40, free_mb: 1 }) }))

describe('a session check refused after another tab logged in again', () => {
  /** The stream drops, and the question about it is still out. */
  async function drop() {
    await start()
    await then(() => events().onerror!())
    return last('session')
  }

  test('leaves the screen, the new list and the stream alone', async () => {
    const a = await drop()
    await news()
    await succeed(last('visits'), [visit])
    const stream = events()
    await refuse(a)
    expect(page()).toBe('in')
    expect(rows()).toBe(1)
    expect(Events.open).toEqual([stream])
  })

  test('is out of date once any later request has succeeded', async () => {
    const a = await drop()
    location.hash = '#settings/recording'
    await then(() => dispatchEvent(new Event('hashchange')))
    await succeed(last('settings'), settings)
    await refuse(a)
    expect(page()).toBe('in')
  })

  test('is out of date once the stream has connected again', async () => {
    const a = await drop()
    await news()
    await refuse(a)
    expect(page()).toBe('in')
  })

  test('still signs out if only an earlier request has succeeded', async () => {
    const a = await drop()
    await succeed(to('visits')[0]!, [visit])
    await refuse(a)
    expect(page()).toBe('out')
  })
})

describe('a session check that was started before one that succeeded', () => {
  async function newer() {
    await then(() => last('session').fail())
    await click('Try again')
    await click('Try again')
    const [a, b] = to('session').slice(-2) as [Request, Request]
    await succeed(b, { user: 'someone' })
    return a
  }

  test('does not sign out when refused late', async () => {
    await refuse(await newer())
    expect(page()).toBe('in')
  })

  test('does not show the camera as unreachable when it fails late', async () => {
    const a = await newer()
    await then(() => a.fail())
    expect(page()).toBe('in')
  })
})

test('a stream that the browser gave up on is opened again, until leaving', async () => {
  await start()
  vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] })
  try {
    const first = events()
    first.readyState = Events.CLOSED
    await then(() => first.onerror!())
    await succeed(last('session'), { user: 'someone' })
    await act(() => vi.advanceTimersByTimeAsync(3000))
    expect(Events.open).toHaveLength(1)
    expect(events()).not.toBe(first)
    // the next one is refused for good
    events().readyState = Events.CLOSED
    await expire()
    await act(() => vi.advanceTimersByTimeAsync(10_000))
    expect(Events.open).toEqual([])
  } finally {
    vi.useRealTimers()
  }
})
