// Linux, Node 22. Compare the same local endpoint in a single container.
import { spawn } from "node:child_process";
import { once } from "node:events";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import assert from "node:assert/strict";

const iterations = 300;
async function sample(name, exe, args) {
  const dir = mkdtempSync(join(tmpdir(), "gateway-"));
  const child = spawn(exe, args, {stdio:["ignore","ignore","inherit"], env:{
    MODEL_PROXY_CONFIG_FILE: "/repo/e2e/providers.json",
    MODEL_PROXY_DATA_DIR: dir, MODEL_PROXY_CATALOG_SYNC_SECS: "0",
    MODEL_PROXY_BIND: "127.0.0.1", MODEL_PROXY_PORT: "4011",
    MODEL_PROXY_ALLOW_INSECURE_HTTP: "1", MODEL_PROXY_ADMIN_TOKEN: "fixture",
  }});
  const exited = once(child, "exit");
  const request = async () => {
    const res = await fetch("http://127.0.0.1:4011/admin/status", {
      headers:{authorization:"Bearer fixture"}, signal:AbortSignal.timeout(2000),
    });
    assert.equal((await res.json()).aliases.planner.available, true);
  };
  try {
    for (let n = 0; ; n++) {
      try { await request(); break; }
      catch (e) { if (child.exitCode !== null || n > 40) throw e; await delay(15); }
    }
    for(let i=0;i<30;i++) await request();
    const stat = () => readFileSync(`/proc/${child.pid}/stat`,"utf8").split(" ").slice(13,15).reduce((a,b)=>a+Number(b),0);
    const cpu=stat(), start=performance.now();
    for(let i=0;i<iterations;i++) await request();
    const elapsed=performance.now()-start;
    const rss=Number(readFileSync(`/proc/${child.pid}/status`,"utf8").match(/VmRSS:\s+(\d+)/)[1]);
    console.log(JSON.stringify({name,iterations,elapsed_ms:Math.round(elapsed),rss_kib:rss,cpu_ticks:stat()-cpu}));
  } finally {
    child.kill();
    await exited;
    rmSync(dir,{recursive:true,force:true});
  }
}
for(let i=0;i<3;i++){
  await sample("reference",process.execPath,["/repo/model-proxy/server.js"]);
  await sample("rust","/usr/local/bin/model-proxy",[]);
}
