const { contextBridge, ipcRenderer } = require("electron");

contextBridge.exposeInMainWorld("capturePicker", {
  sources: () => ipcRenderer.invoke("lira-capture:sources"),
  choose: (id, audio) => ipcRenderer.send("lira-capture:choose", id, audio),
  cancel: () => ipcRenderer.send("lira-capture:cancel"),
});

