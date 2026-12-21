import { execFileSync } from "node:child_process";
import { pathToFileURL } from "node:url";

const required = ["native", "phase-h", "orchestrator", "model-proxy", "worker", "validator", "reviewer", "pm", "openbot"];

export function verify(pr, run, jobs) {
  if (pr.state !== "open" || pr.draft !== false || pr.base.ref !== "main" || !pr.merge_commit_sha)
    throw new Error("PR fechada, em rascunho, fora de main ou sem merge de teste");
  if (run?.event !== "pull_request" || run.head_sha !== pr.head.sha || run.conclusion !== "success" ||
      !run.pull_requests.some(p => p.number === pr.number && p.head.sha === pr.head.sha &&
        p.base.ref === "main" && p.base.sha === pr.base.sha))
    throw new Error("CI ausente, incompleta ou divergente da PR atual");
  if (jobs.length !== required.length) throw new Error("Inventário de jobs divergente");
  for (const name of required) {
    const job = jobs.find(j => j.name === name);
    if (job?.conclusion !== "success" || !job.steps.some(s => s.conclusion === "success"))
      throw new Error(`Job ausente, pulado ou sem sucesso: ${name}`);
    // A API de runs pode devolver dados atuais da PR mesmo em execuções antigas.
    if (name === "native" && !job.steps.some(s =>
      s.name === `Checkout ${pr.merge_commit_sha}` && s.conclusion === "success"))
      throw new Error("O merge de teste atual não foi validado");
  }
  return pr.head.sha;
}

export function repository(env = process.env) {
  const slug = env.GITHUB_REPOSITORY || env.GH_REPO;
  if (slug && !/^[A-Za-z0-9-]+\/[A-Za-z0-9_-][A-Za-z0-9_.-]*$/.test(slug))
    throw new Error("Repositório inválido; use dono/projeto");
  return slug || "{owner}/{repo}";
}

function api(path) {
  return JSON.parse(execFileSync("gh", ["api", "--hostname", "github.com",
    `repos/${repository()}/${path}`], { encoding: "utf8", timeout: 30000, maxBuffer: 8 << 20 }));
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const number = process.argv[2];
  if (!/^[1-9]\d*$/.test(number)) throw new Error("Uso: node e2e/verify-pr-ci.mjs NUMERO");
  const pr = api(`pulls/${number}`);
  const runs = api(`actions/workflows/ci.yml/runs?event=pull_request&head_sha=${pr.head.sha}`);
  const run = runs.workflow_runs.find(r => r.pull_requests.some(p => p.number === pr.number));
  const jobs = run ? api(`actions/runs/${run.id}/jobs?per_page=100`).jobs : [];
  console.log(verify(api(`pulls/${number}`), run, jobs));
}
