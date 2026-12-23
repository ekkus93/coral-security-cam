import { act, cleanup, fireEvent, render, screen } from '@testing-library/react'
import { afterEach, beforeEach, expect, test, vi } from 'vitest'
import { SetupPage } from '../src/Setup'
import { server, type Request } from './server'

let requests: Request[]
beforeEach(() => {
  requests = server()
  // jsdom lays nothing out and can't capture a pointer
  Element.prototype.setPointerCapture = () => {}
  vi.spyOn(Element.prototype, 'getBoundingClientRect').mockReturnValue(new DOMRect(0, 0, 100, 100))
})
afterEach(() => { cleanup(); vi.restoreAllMocks(); vi.unstubAllGlobals() })

const then = (f: () => void) => act(async () => f())
const areas = () => document.querySelectorAll('.zone button').length
async function draw() {
  const picture = document.querySelector('.drawable')!
  await then(() => fireEvent.pointerDown(picture, { clientX: 10, clientY: 10 }))
  await then(() => fireEvent.pointerMove(picture, { clientX: 50, clientY: 50 }))
  await then(() => fireEvent.pointerUp(picture))
}

test('the suggestion can not be edited while it is being saved', async () => {
  render(<SetupPage finish={() => {}} />)
  await then(() => requests[0]!.reply({ phase: 'done', suggestion: { threshold: 0.5, ignore: [], spots: 0, highest: 0, not_empty: false } }))
  await then(() => requests.at(-1)!.reply({ threshold: 0.5, ignore: [] }))
  await draw()
  expect(areas()).toBe(1)
  await then(() => fireEvent.click(screen.getByRole('button', { name: 'Save and test by walking around' })))
  expect(screen.getByRole('slider').matches(':disabled')).toBe(true)
  expect(screen.getByRole('button', { name: 'Remove ignored area 1' }).matches(':disabled')).toBe(true)
  await draw()
  expect(areas()).toBe(1)
  await then(() => requests.at(-1)!.reply({ error: 'No room' }, 500))
  expect(screen.getByRole('slider').matches(':disabled')).toBe(false)
  await draw()
  expect(areas()).toBe(2)
})
