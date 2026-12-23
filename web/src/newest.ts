/**
 * Only the latest request issued counts. `ask` gives a function to call when
 * its reply arrives, which tells whether nothing has been asked since. A reply
 * that counts ends the wait, so `pending` says whether the latest request is
 * still out. `forget` drops everything asked so far, as on leaving the page.
 */
export function newest() {
  let asked = 0
  let answered = 0
  return {
    ask: () => {
      const mine = ++asked
      return () => mine === asked && (answered = mine) > 0
    },
    pending: () => asked > answered,
    forget: () => { answered = ++asked },
  }
}
