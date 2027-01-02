// Inputs: database (one run), requests (scripted observations), fault.
const q = (sql, params = [], wait = false) => tools.sql({database, sql, params, wait});
const step = (sql, params, wait = false) => ({tool_calls: [
    {tool: 'sql', input: {database, sql, params, wait}}
]});
const spawn = (task, script) => tools.spawn_agent({task, role: 'worker', prompt: JSON.stringify(script)});
await q(`CREATE TABLE need(source INTEGER PRIMARY KEY, topic TEXT, sample INTEGER);
         CREATE TABLE advice(topic TEXT PRIMARY KEY, score INTEGER);
         CREATE TABLE report(source INTEGER PRIMARY KEY, score INTEGER)`);

// Scouts ask for a specialist, park and incorporate its answer independently.
await Promise.all(requests.map(([topic, sample], i) => spawn(`scout-${i}`, {steps: [
    step('INSERT INTO need VALUES(?,?,?)', [i, topic, sample]),
    step(`INSERT INTO report SELECT source, sample + score FROM need JOIN advice USING(topic)
          WHERE source=? RETURNING score`, [i], true)
]})));
await q('SELECT count(*) FROM need HAVING count(*)=?', [requests.length], true);
await q("INSERT INTO phase VALUES('ready')");
// Job B is a separate queue turn. Its input gates this run for fault injection.
await q("SELECT 1 FROM phase WHERE name='B'", [], true);
const topics = (await q('SELECT DISTINCT topic FROM need ORDER BY topic')).rows;
const notice = await agent.send(`A: ${topics.length} reviews`);
await q("INSERT INTO phase VALUES('notified')");
if (!await agent.consumed(notice)) throw Error('withdrawn');

// One specialist per distinct request. A refusal must not strand the scouts.
const review = async ([topic], i) => {
    const spec = step(`INSERT INTO advice SELECT topic, max(sample) FROM need
                       WHERE topic=? GROUP BY topic`, [topic]);
    const task = `review-${i}`;
    const {id} = await spawn(task, fault && i === 0 ? {refusal: 'Unavailable'} : spec);
    const ready = q('SELECT score FROM advice WHERE topic=?', [topic], true);
    const refused = tools.read_agent({agent:id, types:['turn_end'], reasons:['refused'], wait:true});
    const first = await Promise.race([ready, refused]);
    if (first.events && first.events[0]?.reason === 'refused') {
        await tools.stop_agent({agent:id});
        await spawn(task, spec);
        await ready;
        return topic;
    }
    return null;
};
const replaced = await Promise.all(topics.map(review));
const totals = await q('SELECT count(*), sum(score) FROM report HAVING count(*)=?', [requests.length], true);
const done = await agent.send('A: reduced');
return [replaced, totals.rows[0], await agent.consumed(done)];
