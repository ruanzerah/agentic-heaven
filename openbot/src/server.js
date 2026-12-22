import fs from "node:fs";
import http from "node:http";
import { fileURLToPath } from "node:url";
import { OpenBotError, isAuthError } from "./errors.js";

const INDEX_PATH = fileURLToPath(new URL("../public/index.html", import.meta.url));
const MAX_BODY_BYTES = 1024 * 1024;
const SAFE_IMAGE_MIME = new Set(["image/png", "image/jpeg", "image/webp", "image/gif"]);

function sendJson(res, status, payload, extraHeaders = {}) {
  const body = JSON.stringify(payload);
  res.writeHead(status, {
    "content-type": "application/json; charset=utf-8",
    "content-length": Buffer.byteLength(body),
    "cache-control": "no-store",
    ...extraHeaders,
  });
  res.end(body);
}

function projectHeaders(projectId) {
  return typeof projectId === "string" && projectId !== ""
    ? { "x-openbot-project": projectId }
    : {};
}

function readJsonBody(req) {
  return new Promise((resolve, reject) => {
    const chunks = [];
    let size = 0;
    req.on("data", (chunk) => {
      size += chunk.length;
      if (size > MAX_BODY_BYTES) {
        reject(new OpenBotError("body too large", { code: "too_large", status: 413 }));
        req.destroy();
        return;
      }
      chunks.push(chunk);
    });
    req.on("end", () => {
      const raw = Buffer.concat(chunks).toString("utf8").trim();
      if (!raw) {
        resolve({});
        return;
      }
      try {
        const parsed = JSON.parse(raw);
        if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
          reject(new OpenBotError("body must be a JSON object", { code: "validation_error", status: 400 }));
          return;
        }
        resolve(parsed);
      } catch {
        reject(new OpenBotError("invalid JSON", { code: "validation_error", status: 400 }));
      }
    });
    req.on("error", reject);
  });
}

function authorized(req, accessToken) {
  if (!accessToken) return true;
  const header = String(req.headers.authorization ?? "");
  if (header === `Bearer ${accessToken}`) return true;
  if (String(req.headers["x-openbot-token"] ?? "") === accessToken) return true;
  return false;
}

function mapError(error) {
  if (error instanceof OpenBotError) {
    return { status: error.status ?? 400, code: error.code, message: error.message };
  }
  if (isAuthError(error)) {
    const code =
      typeof error.code === "string" ? error.code : error.data?.code ?? "unauthorized";
    return { status: 401, code, message: "not authorized in control plane" };
  }
  if (error?.name === "McpToolError") {
    const status =
      error.code === "not_found" ? 404 :
      error.code === "forbidden" ||
      error.code === "forbidden_tool" ||
      error.code === "cross_project" ||
      error.code === "profile_forbidden" ? 403 :
      error.code === "conflict" || error.code === "invalid_state" ? 409 :
      error.code === "validation_error" ? 400 : 502;
    return { status, code: error.code ?? "tool_error", message: error.message };
  }
  if (error?.name === "McpTransportError" || error?.name === "McpRpcError") {
    return { status: 502, code: "control_plane_unavailable", message: "control plane unavailable" };
  }
  return { status: 500, code: "internal_error", message: "OpenBot internal error" };
}

function decodePathSegment(raw) {
  try {
    return decodeURIComponent(raw);
  } catch {
    throw new OpenBotError("invalid path encoding", {
      code: "validation_error",
      status: 400,
    });
  }
}

function missingProject() {
  return new OpenBotError("project_id is required", { code: "validation_error", status: 400 });
}

function notWorkspace() {
  return new OpenBotError("project management requires workspace mode", {
    code: "forbidden_tool",
    status: 403,
  });
}

export function createOpenBotServer({ adapter, accessToken = undefined, logger = null }) {
  if (!adapter) throw new Error("createOpenBotServer requires adapter");
  const workspaceMode = adapter.workspaceMode === true;

  function queryProjectId(url) {
    if (!workspaceMode) return adapter.projectId;
    const raw = url.searchParams.get("project_id");
    if (typeof raw !== "string" || raw.trim() === "") throw missingProject();
    return raw.trim();
  }

  function bodyProjectId(url, body) {
    if (!workspaceMode) return adapter.projectId;
    const raw = body?.project_id ?? url.searchParams.get("project_id");
    if (typeof raw !== "string" || raw.trim() === "") throw missingProject();
    return raw.trim();
  }

  function domain(method, projectId, ...args) {
    return workspaceMode
      ? adapter[method](projectId, ...args)
      : adapter[method](...args);
  }

  return http.createServer(async (req, res) => {
    const url = new URL(req.url ?? "/", "http://localhost");
    const method = req.method ?? "GET";
    try {
      if (method === "GET" && url.pathname === "/health") {
        sendJson(res, 200, { ok: true, service: "openbot" });
        return;
      }
      if (method === "GET" && (url.pathname === "/" || url.pathname === "/index.html")) {
        const html = fs.readFileSync(INDEX_PATH, "utf8");
        res.writeHead(200, {
          "content-type": "text/html; charset=utf-8",
          "content-length": Buffer.byteLength(html),
          "cache-control": "no-store",
        });
        res.end(html);
        return;
      }
      if (!url.pathname.startsWith("/api/")) {
        sendJson(res, 404, { error: { code: "not_found", message: "route not found" } });
        return;
      }
      if (!authorized(req, accessToken)) {
        sendJson(res, 401, { error: { code: "unauthorized", message: "OpenBot token required" } });
        return;
      }
      const path = url.pathname;

      if (method === "GET" && path === "/api/status") {
        const projectId = queryProjectId(url);
        sendJson(res, 200, await adapter.getStatus(projectId));
        return;
      }
      if (method === "GET" && path === "/api/projects") {
        const status = url.searchParams.get("status") ?? undefined;
        sendJson(res, 200, await adapter.listProjects(status));
        return;
      }
      if (method === "POST" && path === "/api/projects") {
        if (!workspaceMode) throw notWorkspace();
        const body = await readJsonBody(req);
        const created = await adapter.createProject(body);
        const projectId =
          typeof created?.project_id === "string" ? created.project_id : body.project_id;
        sendJson(res, 200, created, projectHeaders(projectId));
        return;
      }
      if (method === "POST" && /^\/api\/projects\/[^/]+\/archive$/.test(path)) {
        if (!workspaceMode) throw notWorkspace();
        const projectId = decodePathSegment(path.split("/")[3]);
        const body = await readJsonBody(req);
        const archived = await adapter.archiveProject(projectId, body.confirm_project_id);
        sendJson(
          res,
          200,
          archived,
          projectHeaders(typeof archived?.project_id === "string" ? archived.project_id : projectId),
        );
        return;
      }
      if (method === "PATCH" && /^\/api\/projects\/[^/]+$/.test(path)) {
        if (!workspaceMode) throw notWorkspace();
        const projectId = decodePathSegment(path.split("/")[3]);
        const body = await readJsonBody(req);
        const updated = await adapter.updateProject(projectId, body);
        sendJson(
          res,
          200,
          updated,
          projectHeaders(typeof updated?.project_id === "string" ? updated.project_id : projectId),
        );
        return;
      }
      if (method === "GET" && path === "/api/project") {
        const projectId = queryProjectId(url);
        sendJson(res, 200, await adapter.getProject(projectId));
        return;
      }
      if (method === "GET" && path === "/api/tickets") {
        const projectId = queryProjectId(url);
        sendJson(
          res,
          200,
          await domain("getTickets", projectId, {
            status: url.searchParams.get("status") ?? undefined,
            assignee: url.searchParams.get("assignee") ?? undefined,
            id: url.searchParams.get("id") ?? undefined,
          }),
        );
        return;
      }
      if (method === "POST" && /^\/api\/tickets\/[^/]+\/ready$/.test(path)) {
        const ticketId = decodePathSegment(path.split("/")[3]);
        const body = await readJsonBody(req);
        const projectId = bodyProjectId(url, body);
        sendJson(
          res,
          200,
          await domain("promoteTicket", projectId, ticketId, body.reason ?? ""),
          projectHeaders(projectId),
        );
        return;
      }
      if (method === "GET" && path === "/api/chat") {
        const projectId = queryProjectId(url);
        sendJson(
          res,
          200,
          await domain("getChat", projectId, Number(url.searchParams.get("since_id") ?? 0)),
        );
        return;
      }
      if (method === "POST" && path === "/api/chat") {
        const body = await readJsonBody(req);
        const projectId = bodyProjectId(url, body);
        sendJson(
          res,
          200,
          await domain("sendChat", projectId, body.message, { requestId: body.request_id }),
          projectHeaders(projectId),
        );
        return;
      }
      if (method === "GET" && path === "/api/approvals") {
        const projectId = queryProjectId(url);
        sendJson(
          res,
          200,
          await domain("listApprovals", projectId, url.searchParams.get("status") ?? undefined),
        );
        return;
      }
      if (method === "POST" && path === "/api/approvals/decide") {
        const body = await readJsonBody(req);
        const projectId = bodyProjectId(url, body);
        sendJson(
          res,
          200,
          await domain("decideApprovals", projectId, body),
          projectHeaders(projectId),
        );
        return;
      }
      if (method === "GET" && path === "/api/prs") {
        const projectId = queryProjectId(url);
        sendJson(
          res,
          200,
          await domain("getPrs", projectId, url.searchParams.get("status") ?? undefined),
        );
        return;
      }
      if (method === "GET" && /^\/api\/prs\/[^/]+\/diff$/.test(path)) {
        const prId = decodePathSegment(path.split("/")[3]);
        const projectId = queryProjectId(url);
        sendJson(res, 200, await domain("getPrDiff", projectId, prId));
        return;
      }
      if (method === "GET" && path === "/api/artifacts") {
        const projectId = queryProjectId(url);
        sendJson(
          res,
          200,
          await domain("listArtifacts", projectId, {
            ticket_id: url.searchParams.get("ticket_id") ?? undefined,
            pr_id: url.searchParams.get("pr_id") ?? undefined,
            validation_id: url.searchParams.get("validation_id") ?? undefined,
            kind: url.searchParams.get("kind") ?? undefined,
          }),
        );
        return;
      }
      if (method === "GET" && /^\/api\/artifacts\/[^/]+\/content$/.test(path)) {
        const artifactId = decodePathSegment(path.split("/")[3]);
        const projectId = queryProjectId(url);
        const artifact = await domain("readArtifact", projectId, artifactId);
        const rawMime = String(artifact?.mime ?? "").toLowerCase();
        const encoding = artifact?.encoding;
        // Never echoes arbitrary artifact mime: only safe images inline;
        // everything else becomes text/octet with nosniff + CSP sandbox.
        const mime = SAFE_IMAGE_MIME.has(rawMime)
          ? rawMime
          : rawMime.startsWith("text/")
            ? "text/plain; charset=utf-8"
            : "application/octet-stream";
        let bytes;
        if (encoding === "base64") {
          bytes = Buffer.from(String(artifact?.content ?? ""), "base64");
        } else {
          bytes = Buffer.from(String(artifact?.content ?? ""), "utf8");
        }
        res.writeHead(200, {
          "content-type": mime,
          "content-length": bytes.length,
          "cache-control": "no-store",
          "x-content-type-options": "nosniff",
          "content-security-policy": "default-src 'none'; sandbox",
          "x-artifact-kind": String(artifact?.kind ?? ""),
          "x-artifact-encoding": String(encoding ?? "utf8"),
        });
        res.end(bytes);
        return;
      }
      if (method === "GET" && /^\/api\/artifacts\/[^/]+$/.test(path)) {
        const artifactId = decodePathSegment(path.split("/")[3]);
        const projectId = queryProjectId(url);
        sendJson(res, 200, await domain("readArtifact", projectId, artifactId));
        return;
      }
      sendJson(res, 404, { error: { code: "not_found", message: "route not found" } });
    } catch (error) {
      const mapped = mapError(error);
      logger?.warn?.("HTTP error in OpenBot", {
        method,
        path: url.pathname,
        status: mapped.status,
        code: mapped.code,
        error: String(error?.message ?? error).slice(0, 300),
      });
      sendJson(res, mapped.status, {
        error: { code: mapped.code, message: mapped.message },
      });
    }
  });
}
