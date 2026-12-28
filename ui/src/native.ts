import type { RouterControlApi } from "./types";

declare global {
  interface Window {
    webkit?: { messageHandlers?: { codexSwitch?: { postMessage(body: string): void } } };
    codexReply?: (id: number, ok: boolean, value: unknown) => void;
  }
}

const host = window.webkit?.messageHandlers?.codexSwitch;
if (host && !window.routerControl) {
  let serial = 0;
  const waiting = new Map<number, (ok: boolean, value: unknown) => void>();
  window.codexReply = (id, ok, value) => {
    waiting.get(id)?.(ok, value);
    waiting.delete(id);
  };
  window.routerControl = new Proxy({} as RouterControlApi, {
    get(_, key) {
      if (key === "platform") return "darwin";
      if (key === "getPresence") return async () => ({ mode: "always" });
      if (typeof key !== "string" || ["then", "onOperation", "refreshChatGptAccountQuotas"].includes(key)) return;
      return (...args: unknown[]) => new Promise((resolve, reject) => {
        const id = ++serial;
        const body = JSON.stringify([id, key, args]);
        if (body.length > 65536) throw new Error("Request too large");
        const timeout = window.setTimeout(() => window.codexReply?.(id, false, "Request timed out"),
          key.startsWith("get") ? 30000 : 5500000);
        waiting.set(id, (ok, value) => {
          clearTimeout(timeout);
          if (ok) resolve(value);
          else reject(new Error(String(value)));
        });
        try { host.postMessage(body); }
        catch (error) { window.codexReply?.(id, false, error); }
      });
    },
  });
}
