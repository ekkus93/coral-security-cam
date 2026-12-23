/**
 * Replies can arrive in another order than they were asked for. `ask` gives a
 * function that tells, when a reply arrives, whether it is newer than all
 * before it. `forget` makes everything asked so far too old, as after a change.
 */
export function newest() {
  let asked = 0
  let known = 0
  return {
    ask: () => {
      const mine = ++asked
      return () => mine > known && (known = mine) > 0
    },
    forget: () => { known = asked },
  }
}
