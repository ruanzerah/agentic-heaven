export function createLogger({ base = {}, level = "info" } = {}) {
  const order = { debug: 10, info: 20, warn: 30, error: 40 };
  const threshold = order[String(level).toLowerCase()] ?? order.info;
  function emit(lvl, msg, extra) {
    if ((order[lvl] ?? order.info) < threshold) return;
    const line = JSON.stringify({
      ts: new Date().toISOString(),
      level: lvl,
      msg,
      ...base,
      ...(extra ?? {}),
    });
    process.stderr.write(`${line}\n`);
  }
  return {
    debug: (msg, extra) => emit("debug", msg, extra),
    info: (msg, extra) => emit("info", msg, extra),
    warn: (msg, extra) => emit("warn", msg, extra),
    error: (msg, extra) => emit("error", msg, extra),
  };
}
