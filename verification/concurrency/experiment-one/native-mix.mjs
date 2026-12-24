// Same workload and deadline for a simple JS FIFO, a JS round-robin queue,
// and two Rust policies. All four permit four DSH tasks in total.
import { setTimeout as sleep } from "node:timers/promises";
export const isMix = mode => ["jsLateFifo", "jsLateFair", "rustLateFifo", "rustLateFair"].includes(mode);
export const late = 20;
export const offset = 250_000_000;

function localGate(fair) {
  const queues = Array.from({length:fair?2:1},()=>[]);
  let running=0, next=0;
  return async (source, work) => {
    if (running < 4) ++running;
    else await new Promise(resolve => queues[fair ? source : 0].push(resolve));
    try {
      return await work();
    } finally {
      let granted=false;
      for (let i=0; i<queues.length; ++i) {
        const queue=queues[next];
        next=(next+1)%queues.length;
        if (queue.length) {
          queue.shift()();
          granted=true;
          break;
        }
      }
      if (!granted) --running;
    }
  };
}

export async function mixed(mode, at, rows, run, channel, now) {
  const n=rows.length;
  if (n<=late) throw new RangeError("the first group cannot be empty");
  const local = localGate(mode === "jsLateFair");
  async function submit(i, source) {
    rows[i].arrived=now();
    const execute=()=>run(i);
    const reply=channel
      ? await channel.run(source ? "entry.b":"entry.a", Buffer.byteLength(String(i)),execute)
      : await local(source,execute);
    rows[i].end=now();
    rows[i].valid=reply.request===i && reply.answer==="trace-line-"+String(i).padStart(5,"0");
  }
  const later = async () => {
    while (now()-at<offset) await sleep(Math.max(1, Math.ceil((at+offset-now())/1e6)));
    await Promise.all(Array.from({length:late}, (_,j)=>submit(n-late+j,1)));
  };
  await Promise.all([later(), ...Array.from({length:n-late}, (_,i)=>submit(i,0))]);
}
