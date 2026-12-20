import assert from "node:assert/strict";
import fs from "node:fs";

const [step] = process.argv.slice(2);
const [admin, owner] = fs.readFileSync(0, "utf8").trim().split("\n");
async function call(name, args = {}, token = admin) {
  const res = await fetch("http://orchestrator:8765/mcp", {
    method: "POST",
    headers: { authorization: `Bearer ${token}`, "content-type": "application/json" },
    body: JSON.stringify({ jsonrpc: "2.0", id: 1, method: "tools/call",
      params: { name, arguments: { project_id: "exodus", ...args } } }),
    signal: AbortSignal.timeout(30000),
  });
  const { result, error } = await res.json();
  if (error || result.isError) throw Error(`${name}: ${JSON.stringify(error ?? result.content)}`);
  return JSON.parse(result.content[0].text);
}

function ticket(title) {
  return call("create_ticket", { payload: {
    type: "feature", title, description: "Teste de isolamento",
    acceptance_criteria: ["Provar acesso ao display e ao banco privado"],
    depends_on: [], status: "ready",
  } });
}

if (step === "start") {
  const phases = [
    ["build", "echo 'int main(){}' | c++ -x c++ - -o check"],
    ["lua", `lua5.1 -e 'assert(2+2==4)'`],
    ["server", `python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); s.listen()'`],
    ["visual", 'xdpyinfo >/dev/null && "$VALIDATOR_SCREENSHOT_HELPER" scenario'],
    ["smoke", "./check && grep -qx :91 T-*-attempt-*.txt"],
  ].map(([kind, cmd]) => ({ name: kind, kind, cmd }));
  await call("register_project", {
    repo_path: "/data/workspace/repos/exodus", ticket_ready_mode: "auto",
    human_approval_required: true, required_approvals: 1, smoke_test_cmd: "",
    ci_config: { cmd: "grep -qx :91 T-*-attempt-*.txt" },
    validation_config: { required: true, phases },
  });
  await ticket("Primeiro");
} else if (step === "chat" || step === "reply") {
  const url = "http://openbot:8080/api/chat";
  const headers = { authorization: "Bearer ui-test", "content-type": "application/json" };
  if (step === "chat") {
    assert.equal((await fetch(url)).status, 401);
    const r = await fetch(url, {method:"POST", headers, body:JSON.stringify({message:"Status?"})});
    assert.equal(r.status, 200, await r.text());
  } else {
    const chat = await (await fetch(url, {headers})).json();
    assert.ok(chat.some(m => m.sender === "pm" && m.message === "PM_OK"), JSON.stringify(chat));
    console.log("PHASE_Q_CHAT_OK");
  }
} else if (step === "validate") {
  const prs = await call("list_prs");
  assert.equal(prs.length, 1);
  const [pr] = prs;
  assert.equal(pr.author_agent_id, "worker-1");
  const ci = await call("wait_for_ci", { pr_id: pr.pr_id });
  assert.equal(ci.head_sha, pr.head_sha);
  if (ci.status !== "pass") {
    const diagnostic = /mount: .*permission denied/i.test(ci.logs) ? "mount denied"
      : /bwrap:/i.test(ci.logs) ? "bubblewrap startup"
      : /cgroup/i.test(ci.logs) ? "cgroup" : "unclassified CI failure";
    assert.fail(`CI ${ci.ci_id} status=${ci.status} head=${ci.head_sha}: ${diagnostic}`);
  }
  await call("request_validation", { pr_id: pr.pr_id });
} else if (step === "merge") {
  const [{ pr_id, head_sha }] = await call("list_prs");
  const [validation] = await call("list_validations", { pr_id });
  assert.equal(validation.head_sha, head_sha);
  assert.equal(validation.status, "pass", JSON.stringify(validation));
  assert.deepEqual(validation.phases.map(p => p.status), Array(5).fill("pass"));
  const shots = await call("list_artifacts", { pr_id, validation_id: validation.validation_id,
    kind: "screenshot" });
  assert.equal(shots.length, 3);
  const png = await call("read_artifact", { artifact_id: String(shots[0].artifact_id) }, owner);
  assert.equal(png.encoding, "base64");
  assert.ok(png.content.startsWith("iVBOR"));
  const approval = await call("request_approval", { pr_id });
  assert.equal(approval.head_sha, head_sha);
  await assert.rejects(call("enqueue_merge", { pr_id }), /aprova|approval/i);
  await call("decide_approval", { approval_ids: [approval.approval_id], decision: "approve" }, owner);
  await call("enqueue_merge", { pr_id });
  const { actions } = await call("process_merge_queue");
  assert.equal(actions[0].status, "merged", JSON.stringify(actions));
  assert.equal((await call("get_tickets"))[0].status, "done");
  console.log("PHASE_H_ONE_OK", head_sha);
  await ticket("Segundo");
  await ticket("Terceiro");
} else if (step === "pair") {
  const prs = await call("list_prs", { status: "open" });
  assert.deepEqual(prs.map(p => p.author_agent_id).sort(), ["worker-1", "worker-2"]);
  for (const key of ["head_sha", "branch", "ticket_id"]) {
    assert.equal(new Set(prs.map(p => p[key])).size, 2);
  }
  for (const pr of prs) {
    assert.match(pr.head_sha, /^[a-f0-9]{40}$/);
    const { diff } = await call("get_pr_diff", { pr_id: pr.pr_id });
    assert.ok(diff.includes(`+:9${pr.author_agent_id.at(-1)}`), diff);
  }
  console.log("PHASE_H_TWO_OK");
} else if (step === "bolt-start") {
  await ticket("Bolt RPC A");
  await ticket("Bolt RPC B");
} else if (step === "bolt-check") {
  const tickets = await call("get_tickets");
  const prs = await call("list_prs", { status: "open" });
  const messages = await call("read_chat");
  const deliveries = [];
  for (const id of ["A", "B"]) {
    const target = tickets.find(t => t.title === `Bolt RPC ${id}`);
    assert.equal(target.attempts, 1);
    const matches = prs.filter(p => p.ticket_id === target.ticket_id);
    assert.equal(matches.length, 1);
    const [pr] = matches;
    deliveries.push(pr);
    assert.equal(pr.title, `Bolt imediato ${id}`);
    const { diff } = await call("get_pr_diff", { pr_id: pr.pr_id });
    assert.deepEqual(diff.match(/^\+BOLT_RPC_OK_.*$/gm), [`+BOLT_RPC_OK_${id}`]);
    assert.deepEqual(messages.filter(m => m.message === `BOLT_CHAT_OK_${id}`).map(m => m.sender), [pr.author_agent_id]);
  }
  assert.deepEqual(deliveries.map(p => p.author_agent_id).sort(), ["worker-1", "worker-2"]);
  assert.notEqual(deliveries[0].head_sha, deliveries[1].head_sha);
  assert.notEqual(deliveries[0].branch, deliveries[1].branch);
  console.log("PHASE_S_BOLT_OK");
} else throw Error("etapa desconhecida");
