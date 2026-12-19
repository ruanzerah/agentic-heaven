import fs from "node:fs";
import path from "node:path";

const STATE_VERSION = 1;

function emptyState() {
  return { version: STATE_VERSION, job: null };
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
      throw new Error(`state.json corrompido: ${error.message}`);
    }
    if (
      !parsed ||
      typeof parsed !== "object" ||
      parsed.version !== STATE_VERSION ||
      !(parsed.job === null || (parsed.job && typeof parsed.job === "object"))
    ) {
      throw new Error("state.json com formato invalido");
    }
    this.state = parsed;
    return this.getJob();
  }

  getJob() {
    return this.state.job;
  }

  setJob(job) {
    this.state = { version: STATE_VERSION, job };
    this.persist();
  }

  updateJob(patch) {
    if (!this.state.job) throw new Error("updateJob sem job ativo");
    this.state = {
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
        // fsync de diretorio e best-effort em filesystems sem suporte.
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
