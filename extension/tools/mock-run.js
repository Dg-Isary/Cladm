// 在 Node 里用假的 chrome API 跑 extension/background.js，
// 验证"扩展启动后会自动向本机配置端点取地址"这条逻辑真的成立。
//
// 为什么需要它：新版 Chrome 已经忽略 --load-extension，
// 没法靠启动浏览器来验证；而这条逻辑（轮询 5120~5129、写入 storage、触发上报）
// 是我们写的，值得单独跑一遍。真实的安装链路另由注册表外部安装验证。
//
// 用法：node tools/mock-run.js [配置端点端口]
const fs = require("fs");
const path = require("path");
const vm = require("vm");

const store = {};
const listeners = { alarm: [], installed: [], startup: [], action: [], committed: [], history: [], updated: [], removed: [] };

const chrome = {
  storage: {
    local: {
      async get(keys) {
        const out = {};
        for (const k of keys) if (k in store) out[k] = store[k];
        return out;
      },
      async set(obj) {
        Object.assign(store, obj);
      },
    },
  },
  alarms: {
    create() {},
    onAlarm: { addListener: (f) => listeners.alarm.push(f) },
  },
  runtime: {
    onStartup: { addListener: (f) => listeners.startup.push(f) },
    onInstalled: { addListener: (f) => listeners.installed.push(f) },
  },
  action: { onClicked: { addListener: (f) => listeners.action.push(f) } },
  webNavigation: {
    onCommitted: { addListener: (f) => listeners.committed.push(f) },
    onHistoryStateUpdated: { addListener: (f) => listeners.history.push(f) },
  },
  tabs: {
    async get() {
      return { title: "测试页" };
    },
    onUpdated: { addListener: (f) => listeners.updated.push(f) },
    onRemoved: { addListener: (f) => listeners.removed.push(f) },
  },
};

const src = fs.readFileSync(path.join(__dirname, "..", "background.js"), "utf8");
const sandbox = { chrome, fetch, AbortController, setTimeout, clearTimeout, console, Date, JSON, Map };
sandbox.globalThis = sandbox;
vm.createContext(sandbox);
vm.runInContext(src, sandbox, { filename: "background.js" });

(async () => {
  // 给它一点时间完成 loadState + pollLocalConfig。
  await new Promise((r) => setTimeout(r, 2500));
  const cfg = store["cladm_cfg"] || null;
  console.log("storage.cladm_cfg =", JSON.stringify(cfg));
  // 现在扩展只认本机 relay，不再有"教师端地址"。
  const ok =
    cfg && typeof cfg.relay === "string" && cfg.relay.startsWith("http://127.0.0.1:");
  console.log(ok ? "PASS：扩展自动拿到了本机 relay 地址" : "FAIL：扩展没有拿到 relay 地址");
  process.exit(ok ? 0 : 1);
})();
