import fs from "node:fs";
import path from "node:path";

const STATE_VERSION = 1;

function emptyState() {
  return { version: STATE_VERSION, job: null, pending_claim: null };
}

function isValidPendingClaim(value) {
  if (value === null || value === undefined) return true;
  if (!value || typeof value !== "object" || Array.isArray(value)) return false;
  return (
    typeof value.key === "string" &&
    value.key.length >= 8 &&
    value.key.length <= 200 &&
    /^[A-Za-z0-9._:-]+$/.test(value.key) &&
    typeof value.project_id === "string" &&
    value.project_id.length > 0 &&
    (value.ticket_id === null ||
      value.ticket_id === undefined ||
      typeof value.ticket_id === "string") &&
    typeof value.created_at === "string"
  );
}

export class WorkerState {
  constructor(dataDir) {
    this.dataDir = dataDir;
    this.filePath = path.join(dataDir, "state.json");
    this.state = emptyState();
  }

  load() {
    fs.mkdirSync(this.dataDir, { recursive: true, mode: 0o700 });
    if (!fs.existsSync(this.filePath)) {
      this.state = emptyState();
      return this.getJob();
    }
    const raw = fs.readFileSync(this.filePath, "utf8");
    let parsed;
    try {
      parsed = JSON.parse(raw);
    } catch (error) {
      throw new Error(`corrupted state.json: ${error.message}`);
    }
    if (
      !parsed ||
      typeof parsed !== "object" ||
      parsed.version !== STATE_VERSION ||
      !(parsed.job === null || (parsed.job && typeof parsed.job === "object")) ||
      !isValidPendingClaim(parsed.pending_claim)
    ) {
      throw new Error("state.json has an invalid format");
    }
    this.state = {
      version: STATE_VERSION,
      job: parsed.job,
      pending_claim: parsed.pending_claim ?? null,
    };
    return this.getJob();
  }

  getJob() {
    return this.state.job;
  }

  getPendingClaim() {
    return this.state.pending_claim ?? null;
  }

  setPendingClaim(pendingClaim) {
    if (!isValidPendingClaim(pendingClaim) || pendingClaim === null) {
      throw new Error("invalid pending_claim");
    }
    this.state = { ...this.state, pending_claim: pendingClaim };
    this.persist();
    return pendingClaim;
  }

  clearPendingClaim() {
    if ((this.state.pending_claim ?? null) === null) return;
    this.state = { ...this.state, pending_claim: null };
    if (this.state.job === null) {
      try {
        fs.unlinkSync(this.filePath);
      } catch (error) {
        if (error?.code !== "ENOENT") throw error;
      }
      return;
    }
    this.persist();
  }

  completeClaim(job) {
    this.state = { version: STATE_VERSION, job, pending_claim: null };
    this.persist();
  }

  setJob(job) {
    this.state = { version: STATE_VERSION, job, pending_claim: null };
    this.persist();
  }

  updateJob(patch) {
    if (!this.state.job) throw new Error("updateJob without active job");
    this.state = {
      ...this.state,
      version: STATE_VERSION,
      job: { ...this.state.job, ...patch },
    };
    this.persist();
    return this.state.job;
  }

  clearJob() {
    this.state = emptyState();
    this.persist();
  }

  persist() {
    fs.mkdirSync(this.dataDir, { recursive: true, mode: 0o700 });
    const tmpPath = path.join(
      this.dataDir,
      `.state.${process.pid}.${Date.now()}.${Math.random().toString(16).slice(2)}.tmp`,
    );
    const data = `${JSON.stringify(this.state, null, 2)}\n`;
    let fd;
    try {
      fd = fs.openSync(tmpPath, "wx", 0o600);
      fs.writeFileSync(fd, data, "utf8");
      fs.fsyncSync(fd);
      fs.closeSync(fd);
      fd = undefined;
      fs.renameSync(tmpPath, this.filePath);
      try {
        const dirFd = fs.openSync(this.dataDir, "r");
        try {
          fs.fsyncSync(dirFd);
        } finally {
          fs.closeSync(dirFd);
        }
      } catch {
        // directory fsync is best-effort on filesystems without support.
      }
    } catch (error) {
      if (fd !== undefined) {
        try {
          fs.closeSync(fd);
        } catch {
          // ignore
        }
      }
      try {
        fs.unlinkSync(tmpPath);
      } catch {
        // ignore
      }
      throw error;
    }
  }
}
