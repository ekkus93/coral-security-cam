import { cleanup, render } from '@testing-library/react'
import { afterEach, expect, test } from 'vitest'
import type { Status } from '../src/api'
import { Live } from '../src/Live'

const status: Status = {
  occupied: false, since: 0, people: [], visit: null, recording: false, pause: null, starts: null, visits: 0, temperature: 40, free_mb: null,
}
afterEach(cleanup)
const chip = (change: Partial<Status>) => {
  render(<Live status={{ ...status, ...change }} connected />)
  return document.querySelector('.chip')!.textContent
}

test('a visit with the id zero is running', () => expect(chip({ visit: 0 })).toBe('Starting to record'))

test('a start at time zero is a time', () => expect(chip({ pause: 'schedule', starts: 0 })).toMatch(/^Starts .*12:00/))

test('gaps in the video are reported', () => expect(chip({ visit: 1, pause: 'overload' })).toBe('Video has gaps: too much to do'))
