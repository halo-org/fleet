import {test} from 'node:test';
import assert from 'node:assert/strict';
import {mkdtempSync,rmSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {open} from './host.mjs';
import {setup,work,release,audit} from './swarm.mjs';

function lab(t,n=12) {
  const dir=mkdtempSync(join(tmpdir(),'swarm-'));
  const file=join(dir,'test.db');
  let host=open(file);
  host.db.exec('PRAGMA synchronous=NORMAL');
  setup(host.db,n);
  t.after(()=>{host.db.close();rmSync(dir,{recursive:true});});
  return {host,reopen(){host.db.close();return host=open(file);}};
}

test('same worker role; independent views; no arbitrary query, identity or other worker submission', t=>{
  const {host}=lab(t);
  host.spawn('a',work('red','draft')); host.spawn('b',work('blue','draft')); host.spawn('c',audit());
  const a=host.connect('a'),b=host.connect('b'),c=host.connect('c');
  assert(!JSON.stringify(a.list()).includes('UPDATE'));
  assert.deepEqual(a.call('1','claim'),[{id:1,attempt:1,spec:'spec 1'}]);
  assert.deepEqual(b.call('1','claim'),[{id:2,attempt:1,spec:'spec 2'}]);
  assert.deepEqual(a.call('2','claim'),[]);
  assert.deepEqual(a.call('3','submit',{id:2,attempt:1,draft:'wrong'}),[]);
  assert.throws(()=>a.call('4','claim',{team:'blue'}),/invalid input/);
  assert.throws(()=>a.call('5','decide'),/not granted/);
  assert.throws(()=>b.call('6','sql'),/not granted/);
  assert.throws(()=>c.call('1','claim'),/not granted/);
  assert.deepEqual(c.call('2','summary'),[{team:'blue',stage:'draft',n:6},{team:'red',stage:'draft',n:6}]);
});

test('rollback, lost reply, reopen without the orchestrator, resubmit and revoke', t=>{
  const env=lab(t);
  let h=env.host;
  h.spawn('a',work('red','draft'));
  let a=h.connect('a');
  assert.throws(()=>a.call('1','claim',{},'before'),/interrupted/);
  assert.deepEqual(a.call('inspect','current'),[]);
  assert.throws(()=>a.call('1','claim',{},'after'),/lost/);
  h=env.reopen(); a=h.connect('a');
  assert.deepEqual(a.call('1','claim'),[{id:1,attempt:1,spec:'spec 1'}]);
  assert.throws(()=>a.call('1','current'),/changed call/);
  h.stop('a',release);
  h.spawn('replacement',work('red','draft'));
  const r=h.connect('replacement');
  assert.deepEqual(r.call('1','claim'),[{id:1,attempt:2,spec:'spec 1'}]);
  const stale={id:1,attempt:1,draft:'old'};
  assert.throws(()=>a.call('2','submit',stale),/closed/);
  assert.deepEqual(r.call('2','submit',stale),[]);
  const update={id:1,attempt:2,draft:'new'};
  assert.throws(()=>r.call('3','submit',update,'after'),/lost/);
  h=env.reopen();
  assert.deepEqual(h.connect('replacement').call('3','submit',update),[{id:1,stage:'review'}]);
});

test('orchestrator wires two pipelines; expand, retire and replace workers; review can return drafts', t=>{
  const env=lab(t,120);
  let h=env.host;
  const actors=new Map();
  function spawn(id,team,stage) { h.spawn(id,work(team,stage)); actors.set(id,stage); }
  for(const team of ['red','blue']) {
    spawn(team+'-writer',team,'draft'); spawn(team+'-editor',team,'review');
  }
  h.spawn('reporter',audit());
  let rejected=0,approved=0,tick=0;
  for(;tick<200 && approved<120;tick++) {
    if (tick===3) {
      assert.equal(h.connect('red-writer').call('check','current').length,1);
      h.stop('red-writer',release); actors.delete('red-writer');
      spawn('red-replacement','red','draft');
    }
    if(tick===5) spawn('blue-extra','blue','draft');
    if(tick===30) h=env.reopen();
    for(const [id,stage] of actors) {
      const w=h.connect(id);
      const [job]=w.call(tick+'inspect','current');
      if (!job) {w.call(tick+'take','claim');continue;}
      assert.equal(job.id%2,id.startsWith('red')?1:0);
      const params={id:job.id,attempt:job.attempt};
      if(stage==='draft') {
        assert.equal(w.call(tick+'write','submit',{...params,draft:job.spec+' v'+job.attempt}).length,1);
      } else {
        assert(job.draft.startsWith(job.spec+' v'));
        const accept=job.id%5!==0 || job.attempt>2;
        assert.equal(w.call(tick+'review','decide',{...params,accept}).length,1);
        if(accept)approved++;else rejected++;
      }
    }
  }
  console.log({approved,rejected,tick});
  assert.equal(rejected,24);
  assert.deepEqual(h.connect('reporter').call('summary','summary'),[
    {team:'blue',stage:'done',n:60},{team:'red',stage:'done',n:60}]);
});
