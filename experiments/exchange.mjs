// Standalone scheduling model, not a Fleet integration. Run: node --test exchange.mjs
import {test} from 'node:test';
import assert from 'node:assert/strict';

// Split readiness vs taking delivery, with an editable, withdrawable message.
// A sender may retract A and send B. A wait that wakes for A must not
// silently substitute B, or return to the model with nothing to report.
function* interleave(left,right) {
  if (!left.length || !right.length) {yield [...left,...right]; return;}
  for(const tail of interleave(left.slice(1),right)) yield [left[0],...tail];
  for(const tail of interleave(left,right.slice(1))) yield [right[0],...tail];
}
function simulate(steps, design) {
  const q = ['A'];
  let ready, taken;
  for (const step of steps) {
    if (step === 'withdraw' && q[0]==='A') q.shift();
    if (step === 'send') q.push('B');
    if (step === 'check') {
      ready = q[0];
      if (design === 'take') taken = q.shift();
    }
    if (step === 'return' && ready && design === 'observe') taken = q.shift();
    if (step === 'return' && ready && design === 'recheck' && ready === q[0]) taken = q.shift();
  }
  // If no check succeeded, the operation is still waiting. A failed recheck
  // also goes back to waiting, not a false report to the caller.
  if (!ready || design==='recheck' && !taken) return 'retry';
  return taken === ready ? 'ok' : taken ? 'substituted' : 'empty';
}
for(const design of ['observe','take','recheck']) test(design,()=>{
  const counts = {};
  for (const steps of interleave(['check','return'],['withdraw','send'])) {
    const result = simulate(steps, design);
    counts[result] = (counts[result] || 0) + 1;
  }
  console.log(design, counts);
  assert.equal(Boolean(counts.empty || counts.substituted),design==='observe');
});
