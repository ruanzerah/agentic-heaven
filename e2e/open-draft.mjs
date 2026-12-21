import { execFileSync } from "node:child_process";
import { pathToFileURL } from "node:url";

// Run from the operator's trusted copy, without checking out the contribution.
export function openDraft(repo, branch, title, gh) {
  if (!/^[\w-]+\/[\w-][\w.-]*$/.test(repo) ||
      !/^[\w][\w./-]*$/.test(branch) || branch.includes("..") ||
      branch === "main" || !title?.trim())
    throw Error("Usage: node e2e/open-draft.mjs owner/repo branch 'Title'");
  const base = `repos/${repo}`;
  const existing = gh(`${base}/pulls?state=open&head=${repo.split("/")[0]}:${encodeURIComponent(branch)}`);
  if (existing.length) return existing[0].html_url;
  const template = gh(`${base}/contents/.github/pull_request_template.md?ref=main`);
  if (template.encoding !== "base64" || !template.content) throw Error("Template missing on main");
  const body = Buffer.from(template.content, "base64").toString("utf8");
  return gh(`${base}/pulls`, { base: "main", head: branch, title, body, draft: true }).html_url;
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const [, , repo, branch, title] = process.argv;
  console.log(openDraft(repo, branch, title, (path, data) => {
    const args = ["api", "--hostname", "github.com", path];
    if (data) args.push("--method", "POST", "--input", "-");
    return JSON.parse(execFileSync("gh", args, { input: JSON.stringify(data), timeout: 30000 }));
  }));
}
