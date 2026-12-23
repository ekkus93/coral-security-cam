// npm test
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { newest } from '../src/newest.ts'

test('replies in order all count', () => {
  const { ask } = newest()
  const [a, b] = [ask(), ask()]
  assert.deepEqual([a(), b()], [true, true])
})

test('an older reply never replaces a newer one', () => {
  const { ask } = newest()
  const [a, b, c] = [ask(), ask(), ask()]
  assert.deepEqual([b(), a(), c()], [true, false, true])
})

test('nothing asked before a deletion counts after it', () => {
  const { ask, forget } = newest()
  const [a, b] = [ask(), ask()]
  assert.equal(a(), true)
  forget()
  const c = ask()
  assert.deepEqual([b(), c()], [false, true])
})
