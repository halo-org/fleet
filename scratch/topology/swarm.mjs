// The orchestration program. The host executes fixed, single-statement tools
// using bound arguments. SQLite holds work and ownership, not the parent's heap.
export function setup(db, n) {
  db.exec(`CREATE TABLE jobs(id INTEGER PRIMARY KEY, spec TEXT, team TEXT, stage TEXT,
    holder TEXT, attempt INTEGER DEFAULT 0, draft TEXT, author TEXT, verdict TEXT);
    CREATE UNIQUE INDEX one_job_per_worker ON jobs(holder) WHERE holder IS NOT NULL`);
  const insert=db.prepare(`INSERT INTO jobs(id,spec,team,stage) VALUES (?,?,?,'draft')`);
  for(let i=1;i<=n;i++) insert.run(i,`spec ${i}`,i%2?'red':'blue');
}

const caller={caller:true};
const field=field=>({field});
const fixed=fixed=>({fixed});

// Local factory for this particular swarm. Manifest is data, not a JS closure.
export function work(team,stage) {
  const reviewing=stage==='review';
  const fields={id:'number',attempt:'number'};
  return {
    claim:{description:`Take one ${team} ${stage} job. Empty if none available.`,fields:{},
      sql:`UPDATE jobs SET holder=?, attempt=attempt+1 WHERE id=(
        SELECT id FROM jobs WHERE team=? AND stage=? AND holder IS NULL
        AND NOT EXISTS(SELECT 1 FROM jobs WHERE holder=?) ORDER BY id LIMIT 1
      ) RETURNING id,attempt,spec${reviewing?',draft':''}`,
      bindings:[caller,fixed(team),fixed(stage),caller]},
    current:{description:'Recover your active job.',fields:{},
      sql:`SELECT id,attempt,spec${reviewing?',draft':''} FROM jobs WHERE holder=?`,bindings:[caller]},
    ...(reviewing ? {
      decide:{description:'Approve a draft or send it back.',fields:{...fields,accept:'boolean'},
        sql:`UPDATE jobs SET stage=CASE WHEN ? THEN 'done' ELSE 'draft' END, holder=NULL,
          verdict=? WHERE id=? AND attempt=? AND holder=? AND stage='review' RETURNING id,stage`,
        bindings:[field('accept'),caller,field('id'),field('attempt'),caller]}
    } : {
      submit:{description:'Send your finished draft to review.',fields:{...fields,draft:'string'},
        sql:`UPDATE jobs SET stage='review',holder=NULL,draft=?,author=?
          WHERE id=? AND attempt=? AND holder=? AND stage='draft' RETURNING id,stage`,
        bindings:[field('draft'),caller,field('id'),field('attempt'),caller]}
    })
  };
}
export function release(db,child) {
  db.prepare('UPDATE jobs SET holder=NULL WHERE holder=?').run(child);
}
export function audit() {
  return {summary:{description:'Read totals across teams, never individual drafts.',fields:{},
    sql:`SELECT team, stage, count(*) AS n FROM jobs GROUP BY team,stage ORDER BY team,stage`,bindings:[]}};
}
