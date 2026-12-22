import fs from "node:fs";
import http from "node:http";
import { fileURLToPath } from "node:url";
import { OpenBotError, isAuthError } from "./errors.js";

const INDEX_PATH = fileURLToPath(new URL("../public/index.html", import.meta.url));
const MAX_BODY_BYTES = 1024 * 1024;
const SAFE_IMAGE_MIME = new Set(["image/png", "image/jpeg", "image/webp", "image/gif"]);

function sendJson(res, status, payload) {
  const body = JSON.stringify(payload);
  res.writeHead(status, {
    "content-type": "application/json; charset=utf-8",
    "content-length": Buffer.byteLength(body),
    "cache-control": "no-store",
  });
  res.end(body);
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

export function createOpenBotServer({ adapter, accessToken = undefined, logger = null }) {
  if (!adapter) throw new Error("createOpenBotServer requires adapter");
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
        sendJson(res, 200, await adapter.getStatus());
        return;
      }
      if (method === "GET" && path === "/api/tickets") {
        sendJson(
          res,
          200,
          await adapter.getTickets({
            status: url.searchParams.get("status") ?? undefined,
            assignee: url.searchParams.get("assignee") ?? undefined,
            id: url.searchParams.get("id") ?? undefined,
          }),
        );
        return;
      }
      if (method === "POST" && /^\/api\/tickets\/[^/]+\/ready$/.test(path)) {
        const ticketId = decodeURIComponent(path.split("/")[3]);
        const body = await readJsonBody(req);
        sendJson(res, 200, await adapter.promoteTicket(ticketId, body.reason ?? ""));
        return;
      }
      if (method === "GET" && path === "/api/chat") {
        sendJson(res, 200, await adapter.getChat(Number(url.searchParams.get("since_id") ?? 0)));
        return;
      }
      if (method === "POST" && path === "/api/chat") {
        const body = await readJsonBody(req);
        sendJson(
          res,
          200,
          await adapter.sendChat(body.message, { requestId: body.request_id }),
        );
        return;
      }
      if (method === "GET" && path === "/api/approvals") {
        sendJson(
          res,
          200,
          await adapter.listApprovals(url.searchParams.get("status") ?? undefined),
        );
        return;
      }
      if (method === "POST" && path === "/api/approvals/decide") {
        const body = await readJsonBody(req);
        sendJson(res, 200, await adapter.decideApprovals(body));
        return;
      }
      if (method === "GET" && path === "/api/prs") {
        sendJson(res, 200, await adapter.getPrs(url.searchParams.get("status") ?? undefined));
        return;
      }
      if (method === "GET" && /^\/api\/prs\/[^/]+\/diff$/.test(path)) {
        const prId = decodeURIComponent(path.split("/")[3]);
        sendJson(res, 200, await adapter.getPrDiff(prId));
        return;
      }
      if (method === "GET" && path === "/api/artifacts") {
        sendJson(
          res,
          200,
          await adapter.listArtifacts({
            ticket_id: url.searchParams.get("ticket_id") ?? undefined,
            pr_id: url.searchParams.get("pr_id") ?? undefined,
            validation_id: url.searchParams.get("validation_id") ?? undefined,
            kind: url.searchParams.get("kind") ?? undefined,
          }),
        );
        return;
      }
      if (method === "GET" && /^\/api\/artifacts\/[^/]+\/content$/.test(path)) {
        const artifactId = decodeURIComponent(path.split("/")[3]);
        const artifact = await adapter.readArtifact(artifactId);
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
        const artifactId = decodeURIComponent(path.split("/")[3]);
        sendJson(res, 200, await adapter.readArtifact(artifactId));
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
