import http from "node:http";

// Executed by CodingTools inside the worker.
const command = `set -eu
test "$(id -u)" = 10001
test -z "\${ORCHESTRATOR_TOKEN:-}"
test ! -w /workspace-src/repos/default/.git
test ! -r /data/state.json
test "$DISPLAY" = ":91"
test "$WORKER_DB_HOST" = "worker-db"
getent hosts worker-db >/dev/null
xdpyinfo >/dev/null
scrot /tmp/check.png
test -s /tmp/check.png
for dir in /workspace /data/agent /workspace-shared/incoming/default; do
  test ! -e "$dir/marker" || test "$(cat "$dir/marker")" = "$DISPLAY"
  echo "$DISPLAY" > "$dir/marker"
done
db() { MYSQL_PWD="$WORKER_DB_PASSWORD" mariadb -h "$WORKER_DB_HOST" -P "$WORKER_DB_PORT" -u "$WORKER_DB_USER" "$WORKER_DB_NAME" -NBe "$1"; }
db "CREATE TABLE IF NOT EXISTS marker (id INT PRIMARY KEY, display_id VARCHAR(8)); INSERT IGNORE INTO marker VALUES (1, '$DISPLAY')"
test "$(db 'SELECT display_id FROM marker')" = "$DISPLAY"
echo "$DISPLAY" > "$(git branch --show-current | cut -d/ -f2).txt"
echo CHECK_OK`;

http.createServer(async (req, res) => {
  if (req.url === "/health") return res.end("ok");
  if (req.headers.authorization !== "Bearer provider-test") return res.writeHead(401).end();
  if (req.url !== "/v1/chat/completions") return res.writeHead(404).end();
  let raw = "";
  for await (const chunk of req) raw += chunk;
  const { messages, stream, model, tools } = JSON.parse(raw);
  if (!stream) {
    const content = JSON.stringify(model === "planner"
      ? {reply: "PM_OK", actions: []}
      : { decision: "approve", summary: "ok", comments: [] });
    return res.end(JSON.stringify({ choices: [{ message: { role: "assistant", content } }] }));
  }
  const bolt = messages.filter(m => m.role === "user")
    .map(m => JSON.stringify(m.content).match(/Bolt RPC ([AB])\b/)?.[1]).find(Boolean);
  if (bolt && tools?.map(t => t.function.name).sort().join() !== "bash,codemode,edit,find,grep,list_prs,ls,open_pr,post_chat,read,tool_search,write") {
    return res.writeHead(400).end("unexpected Bolt tool profile");
  }
  const result = messages.find(m => m.role === "tool");
  if (result && !bolt && !JSON.stringify(result).includes("CHECK_OK")) {
    console.error(result.content);
    return res.writeHead(400).end("worker check failed");
  }
  const results = messages.filter(m => m.role === "tool");
  const steps = [
    ["post_chat", { message: `BOLT_CHAT_OK_${bolt}` }, "message_id"],
    ["write", { path: "bolt.txt", content: "BOLT_PENDING\n" }, "bolt.txt"],
    ["read", { path: "bolt.txt" }, "BOLT_PENDING"],
    ["edit", { path: "bolt.txt", edits: [{ oldText: "BOLT_PENDING", newText: `BOLT_RPC_OK_${bolt}` }] }, "bolt.txt"],
    ["ls", {}, "bolt.txt"],
    ["find", { pattern: "*.txt" }, "bolt.txt"],
    ["grep", { pattern: "BOLT_RPC" }, `BOLT_RPC_OK_${bolt}`],
    ["bash", { command }, "CHECK_OK"],
    ["codemode", { code: 'return await tools.read({path:"bolt.txt"})' }, `BOLT_RPC_OK_${bolt}`],
    ["open_pr", { title: `Immediate Bolt ${bolt}` }, "pr_id"],
  ];
  if (bolt) {
    const failed = results.findIndex((m, i) => !steps[i] || !JSON.stringify(m.content).includes(steps[i][2]));
    if (failed >= 0) {
      console.error("unexpected Bolt result:", steps[failed]?.[0]);
      return res.writeHead(400).end("unexpected Bolt tool result");
    }
  }
  res.writeHead(200, { "content-type": "text/event-stream" });
  function send(delta, finish_reason = null) {
    const chunk = { id: "fixture", model, object: "chat.completion.chunk",
      choices: [{ index: 0, delta, finish_reason }] };
    res.write(`data: ${JSON.stringify(chunk)}\n\n`);
  }
  send({ role: "assistant" });
  const step = bolt && steps[results.length];
  if (step) send({ tool_calls: [{ index: 0, id: `call_${results.length + 1}`, type: "function",
    function: { name: step[0], arguments: JSON.stringify(step[1]) } }] });
  else if (result) send({ content: "Verified." });
  else send({ tool_calls: [{ index: 0, id: "call_1", type: "function",
    function: { name: "bash", arguments: JSON.stringify({ command }) } }] });
  send({}, result && !step ? "stop" : "tool_calls");
  res.end("data: [DONE]\n\n");
}).listen(4000);
