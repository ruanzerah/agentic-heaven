const { contextBridge } = require("electron");
contextBridge.exposeInMainWorld("rendererSandboxed", process.sandboxed);
