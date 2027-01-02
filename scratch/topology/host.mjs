// Generic test host. No knowledge of pipelines, roles, jobs, or stages.
// Only the orchestrator has this object; agents get a listing and an invocation facade.
import {DatabaseSync} from 'node:sqlite';

export function open(file) {
  const db = new DatabaseSync(file);
  db.exec(`CREATE TABLE IF NOT EXISTS grants(child TEXT PRIMARY KEY, manifest TEXT, active INTEGER);
    CREATE TABLE IF NOT EXISTS receipts(child TEXT, call TEXT, args TEXT, output TEXT, PRIMARY KEY(child,call))`);
  function atomic(f) {
    db.exec('BEGIN IMMEDIATE');
    try { const value = f(); db.exec('COMMIT'); return value; }
    catch (e) { db.exec('ROLLBACK'); throw e; }
  }
  function tools(child) {
    const row = db.prepare('SELECT manifest FROM grants WHERE child=? AND active=1').get(child);
    if (!row) throw Error('closed');
    return JSON.parse(row.manifest);
  }
  return {
    db,
    spawn(child, manifest) {
      db.prepare('INSERT INTO grants VALUES(?,?,1)').run(child,JSON.stringify(manifest));
    },
    stop(child, cleanup) {
      atomic(()=>{
        db.prepare('UPDATE grants SET active=0 WHERE child=?').run(child);
        cleanup?.(db,child);
      });
    },
    connect(child) {
      // Trusted host binds stable caller identity. Call IDs are host assigned.
      return {
        list:()=>Object.fromEntries(Object.entries(tools(child)).map(([k,v])=>[k,{description:v.description,fields:v.fields}])),
        call(call,name,input={},fault='') {
          const output = atomic(()=>{
            const allowed = tools(child);
            if (!Object.hasOwn(allowed,name)) throw Error('not granted');
            const {fields,sql,bindings} = allowed[name];
            if (Object.keys(input).length!==Object.keys(fields).length ||
                Object.entries(fields).some(([k,t])=>!Object.hasOwn(input,k) || typeof input[k]!==t)) throw Error('invalid input');
            const args=JSON.stringify([name,...Object.keys(fields).map(k=>input[k])]);
            const receipt=db.prepare('SELECT * FROM receipts WHERE child=? AND call=?').get(child,call);
            if (receipt) {
              if (args!==receipt.args) throw Error('changed call');
              return JSON.parse(receipt.output);
            }
            const params = bindings.map(b=>b.field ? (typeof input[b.field] === "boolean" ? Number(input[b.field]) : input[b.field]) : b.caller ? child : b.fixed);
            const result=db.prepare(sql).all(...params);
            if (fault==='before') throw Error('interrupted before commit');
            db.prepare('INSERT INTO receipts VALUES(?,?,?,?)').run(child,call,args,JSON.stringify(result));
            return result;
          });
          if (fault==='after') throw Error('lost response');
          return JSON.parse(JSON.stringify(output));
        }
      };
    }
  };
}
