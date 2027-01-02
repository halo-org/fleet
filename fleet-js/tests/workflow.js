// Model stub: each writer needs to look up its own private item mid-task.
// One in eight drafts requests an independent review. Names, not DB credentials,
// are visible to the workers. Each worker has an implied identity from its caller.
async function ask(agent, prompt) {
  const text = await tools.message_agent({agent, prompt: JSON.stringify(prompt)});
  return JSON.parse(text);
}
async function lookup(who) {
  return await tools.lookup({key: who});
}
async function run(i) {
  const agent = 'w'+i;
  let answer = await ask(agent, {write: i});
  if (mode === 'turn') {
    if (answer.request !== 'lookup') throw Error('bad request');
    answer = await ask(agent, {data: await lookup(agent)});
  }
  if (answer.review) {
    const reviewer = 'review'+i;
    await tools.spawn_agent({task:reviewer, role:'reviewer'});
    const review = await ask(reviewer, {review:answer.text});
    if (!review.ok) throw Error('rejected');
    await tools.stop_agent({agent:reviewer}); // stub uses name as ID
  }
  return answer.text;
}
async function serve() {
  for (let j=0;j<n;j++) {
    const {caller} = await host.receive();
    await host.reply({caller, data:await lookup(caller)});
  }
}
const ids=[];
for (let i=0;i<n;i++) ids.push(i);
await Promise.all(ids.map(i=>tools.spawn_agent({task:'w'+i,role:'writer'})));
const listener = mode === 'callback' ? serve() : null;
let count=0;
const done=[];
async function loop() {
  while (count<n) {
    const i=count++;
    done.push(await run(i));
  }
}
await Promise.all(ids.slice(0,window).map(()=>loop()));
await listener;
await agent.send('completed '+done.length);
return done.sort();
