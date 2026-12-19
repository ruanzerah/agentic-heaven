export function createLogger({ stream = process.stderr, base = {} } = {}) {
  function emit(level, message, fields = {}) {
    const entry = {
      ts: new Date().toISOString(),
      level,
      msg: message,
      ...base,
      ...fields,
    };
    stream.write(`${JSON.stringify(entry)}\n`);
  }
  return {
    debug(message, fields) {
      if (process.env.WORKER_LOG_LEVEL === "debug") emit("debug", message, fields);
    },
    info(message, fields) {
      emit("info", message, fields);
    },
    warn(message, fields) {
      emit("warn", message, fields);
    },
    error(message, fields) {
      emit("error", message, fields);
    },
  };
}
