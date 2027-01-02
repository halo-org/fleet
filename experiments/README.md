# Wait and request sketches

Run `node --test experiments/*.mjs` from this branch. These are standalone
Node sketches, not Fleet changes or a benchmark. No real provider, VM, storage,
permissions, interruption, retries or cycle detection. In Fleet a foreground
join caught in a consumption cycle can be rejected rather than hang.

- `live.mjs` drives async producers and consumers. The owner accepts an update
  into its conversation, while scripts take commands from their own inboxes.
  Direct replies resolve requests, not inbox items. The final tests compare
  changing turns, joining only and accepting an update while waiting. The
  end-turn case models just the first client-first queue selection, not the
  rest of the next turn. The second wait in the two blocked cases is a test
  harness rescue, not an operation available to a model stuck in a tool call.
- `exchange.mjs` enumerates all six orderings of two two-step operations:
  check then report delivery, and withdraw A then send B. It tests the promise
  that reporting acceptance of A means A was actually delivered. Readiness
  alone is fine for a caller prepared to recheck, not that promise.
