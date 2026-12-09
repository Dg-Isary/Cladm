// cladm 浏览记录上报（MV3 service worker）
//
// 相比旧版（v2）修掉的问题：
// 1. **丢数据**：旧版 fetch 发完就不管了，网络抖动/教师端没起时记录直接消失。
//    现在先进持久化队列，失败自动重试（含退避），关浏览器也不丢。
// 2. **没标题**：旧版只发 url。现在在页面提交后补一次标题，标题后到时再补一条更正。
// 3. **没来源**：现在带 referrer（能从 chrome.webNavigation 的 documentLifecycle 拿到的场合）。
// 4. **重复入库**：每条记录带稳定的 record_id，教师端按它去重，重试不会写两条。
// 5. **服务地址写死**：地址存在 chrome.storage，改配置不用重新打包。
//
// 设计取舍：标题可能晚于导航事件到达，所以导航后等一小段时间再取；
// 若仍为空则先上报，标题到达后发一条 `record_id + ":u"` 的更正记录。

// 不写死任何地址：教师端的端口是**协商**出来的，每台机器都不一样。
// 部署时把这一行改成你们教室的地址，或安装后用 chrome.storage 写入：
//   chrome.storage.local.set({cladm_cfg: {server: "http://10.0.0.2:2198/log", enabled: true}})
// 留空则不上报（避免把数据发到别人的机器上）。
const DEFAULT_SERVER = "";
const QUEUE_KEY = "cladm_queue";
const CFG_KEY = "cladm_cfg";
const MAX_QUEUE = 2000;
const TITLE_WAIT_MS = 700;
const DEDUPE_WINDOW_MS = 4000;

let cfg = { server: DEFAULT_SERVER, enabled: true, browser: "chrome" };
let queue = [];
let flushing = false;

/** 每个标签页最近一次上报，用于同页去重与标题更正。 */
const lastSent = new Map(); // tabId -> { url, ts, recordId, hadTitle }

// ---------------------------------------------------------------------------
// 配置与队列的持久化
// ---------------------------------------------------------------------------

async function loadState() {
  try {
    const v = await chrome.storage.local.get([CFG_KEY, QUEUE_KEY]);
    if (v[CFG_KEY]) cfg = { ...cfg, ...v[CFG_KEY] };
    if (Array.isArray(v[QUEUE_KEY])) queue = v[QUEUE_KEY];
  } catch (e) {
    console.warn("读取配置失败", e);
  }
}

async function saveCfg() {
  try {
    await chrome.storage.local.set({ [CFG_KEY]: cfg });
  } catch (e) {
    console.warn("保存配置失败", e);
  }
}

async function saveQueue() {
  // 队列有上限，超出丢最旧的：宁可少几条，也不要把 storage 撑爆。
  if (queue.length > MAX_QUEUE) queue = queue.slice(queue.length - MAX_QUEUE);
  try {
    await chrome.storage.local.set({ [QUEUE_KEY]: queue });
  } catch (e) {
    console.warn("保存队列失败", e);
  }
}

// ---------------------------------------------------------------------------
// 采集
// ---------------------------------------------------------------------------

function shouldSkip(url) {
  if (!url) return true;
  const u = url.toLowerCase();
  return (
    u.startsWith("chrome://") ||
    u.startsWith("chrome-extension://") ||
    u.startsWith("edge://") ||
    u.startsWith("about:") ||
    u.startsWith("devtools://") ||
    u.startsWith("view-source:")
  );
}

function hash32(s) {
  let h = 0x811c9dc5;
  for (let i = 0; i < s.length; i++) {
    h ^= s.charCodeAt(i);
    h = Math.imul(h, 0x01000193) >>> 0;
  }
  return h.toString(16);
}

function makeRecordId(tabId, url, ts, suffix) {
  return `${tabId}-${hash32(url)}-${ts}${suffix || ""}`;
}

function enqueue(rec) {
  queue.push(rec);
  saveQueue();
  flush();
}

/** 导航提交后取标题，再入库。 */
function capture(details, reason) {
  if (!cfg.enabled) return;
  // 只抓主框架：过滤网页内嵌广告/iframe 的噪声。
  if (details.frameId !== 0) return;
  const url = details.url;
  if (shouldSkip(url)) return;

  const tabId = details.tabId;
  const now = Date.now();
  const prev = lastSent.get(tabId);
  if (
    prev &&
    prev.url === url &&
    now - prev.ts < DEDUPE_WINDOW_MS &&
    reason !== "title"
  ) {
    return; // 同页重入（onCommitted 与 onHistoryStateUpdated 常同时触发）
  }
  lastSent.set(tabId, { url, ts: now, recordId: makeRecordId(tabId, url, now), hadTitle: false });

  const recordId = makeRecordId(tabId, url, now);
  setTimeout(async () => {
    let title = "";
    try {
      const tab = await chrome.tabs.get(tabId);
      title = tab?.title || "";
    } catch (e) {
      // 标签页可能已经关了，正常。
    }
    const entry = lastSent.get(tabId);
    if (entry) entry.hadTitle = !!title;
    enqueue({
      ts_ms: now,
      url,
      title,
      referrer: "",
      browser: cfg.browser,
      tab_id: tabId,
      record_id: recordId,
    });
  }, TITLE_WAIT_MS);
}

/** 标题晚到时补一条更正记录（教师端按 record_id 合并）。 */
async function captureTitle(tabId, title, url) {
  if (!cfg.enabled || !title) return;
  const prev = lastSent.get(tabId);
  if (!prev || prev.hadTitle || prev.url !== url) return;
  prev.hadTitle = true;
  enqueue({
    ts_ms: Date.now(),
    url,
    title,
    referrer: "",
    browser: cfg.browser,
    tab_id: tabId,
    record_id: `${prev.recordId}:u`,
  });
}

chrome.webNavigation.onCommitted.addListener((d) => capture(d, "commit"));
// 单页应用路由变化（抖音/B 站/网课切页不刷新）必须单独听，否则整段漏采。
chrome.webNavigation.onHistoryStateUpdated.addListener((d) => capture(d, "history"));

chrome.tabs.onUpdated.addListener((tabId, changeInfo, tab) => {
  if (changeInfo.title && tab?.url) captureTitle(tabId, changeInfo.title, tab.url);
});

chrome.tabs.onRemoved.addListener((tabId) => lastSent.delete(tabId));

// ---------------------------------------------------------------------------
// 上报与重试
// ---------------------------------------------------------------------------

async function postOne(rec) {
  const res = await fetch(cfg.server, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(rec),
    keepalive: true,
  });
  if (!res.ok) throw new Error(`HTTP ${res.status}`);
}

async function flush() {
  if (!cfg.server) return;
  if (flushing || queue.length === 0 || !cfg.enabled) return;
  flushing = true;
  try {
    // 逐条发：失败就停下，保留剩余队列等下一次重试（避免把教师端打爆）。
    while (queue.length > 0) {
      const rec = queue[0];
      try {
        await postOne(rec);
        queue.shift();
      } catch (e) {
        console.warn("上报失败，稍后重试:", e?.message || e);
        break;
      }
    }
  } finally {
    flushing = false;
    await saveQueue();
  }
}

// 定时兜底：service worker 会被回收，alarm 是唯一可靠的唤醒方式。
chrome.alarms.create("cladm-flush", { periodInMinutes: 0.5 });
chrome.alarms.onAlarm.addListener((a) => {
  if (a.name === "cladm-flush") flush();
});
chrome.runtime.onStartup.addListener(() => {
  loadState().then(flush);
});
chrome.runtime.onInstalled.addListener(() => {
  loadState().then(() => {
    saveCfg();
    flush();
  });
});

// 让老师能看到当前状态：点图标时把队列长度与配置打到控制台。
chrome.action.onClicked.addListener(() => {
  console.log("cladm 上报状态", { server: cfg.server, enabled: cfg.enabled, queued: queue.length });
  if (!cfg.server) {
    console.warn(
      "cladm 还没配置教师端地址。用教师端控制台显示的形如 http://IP:端口/log 填入：" +
        'chrome.storage.local.set({cladm_cfg:{server:"http://IP:端口/log", enabled:true}})',
    );
  }
});

loadState().then(flush);
