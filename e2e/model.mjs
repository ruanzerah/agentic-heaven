import http from "node:http";

// Executado pelo CodingTools dentro de cada worker, inclusive na rodada dupla.
const command = `set -eu
test "$(id -u)" = 10001
test -z "\${ORCHESTRATOR_TOKEN:-}"
test ! -w /workspace-src/repos/exodus/.git
test ! -r /data/state.json
case "$DISPLAY:$WORKER_DB_HOST" in
  :91:worker-1-db) other=2 ;;
  :92:worker-2-db) other=1 ;;
  *) exit 2 ;;
esac
! getent hosts worker-$other-db || exit 3
! xdpyinfo -display :9$other 2>/dev/null || exit 4
xdpyinfo >/dev/null
scrot /tmp/check.png
test -s /tmp/check.png
for dir in /workspace /data/agent /workspace-shared/incoming/exodus; do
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
  const bolt = messages.some(m => m.role === "user" && JSON.stringify(m.content).includes("Bolt RPC"));
  if (bolt && tools?.map(t => t.function.name).sort().join() !== "edit,list_prs,post_chat,read,write") {
    return res.writeHead(400).end("unexpected Bolt tool profile");
  }
  const result = messages.find(m => m.role === "tool");
  if (result && !bolt && !JSON.stringify(result).includes("CHECK_OK")) {
    console.error(result.content);
    return res.writeHead(400).end("worker check failed");
  }
  res.writeHead(200, { "content-type": "text/event-stream" });
  function send(delta, finish_reason = null) {
    const chunk = { id: "fixture", model, object: "chat.completion.chunk",
      choices: [{ index: 0, delta, finish_reason }] };
    res.write(`data: ${JSON.stringify(chunk)}\n\n`);
  }
  send({ role: "assistant" });
  const chat = bolt && !result;
  const write = bolt && messages.filter(m => m.role === "tool").length === 1;
  if (chat) send({ tool_calls: [{ index: 0, id: "call_1", type: "function",
    function: { name: "post_chat", arguments: JSON.stringify({message:"BOLT_CHAT_OK"}) } }] });
  else if (write) send({ tool_calls: [{ index: 0, id: "call_2", type: "function",
    function: { name: "write", arguments: JSON.stringify({path:"bolt.txt", content:"BOLT_RPC_OK\n"}) } }] });
  else if (result) send({ content: "Verificado." });
  else send({ tool_calls: [{ index: 0, id: "call_1", type: "function",
    function: { name: "bash", arguments: JSON.stringify({ command }) } }] });
  send({}, result && !write ? "stop" : "tool_calls");
  res.end("data: [DONE]\n\n");
}).listen(4000);
