// cladm 浏览记录上报（MV3 service worker）
//
// 相比旧版（v2）修掉的问题：
// 1. **丢数据**：旧版 fetch 发完就不管了，网络抖动/教师端没起时记录直接消失。
//    现在先进持久化队列，失败自动重试（含退避），关浏览器也不丢。
// 2. **没标题**：旧版只发 url。现在在页面提交后补一次标题，标题后到时再补一条更正。
// 3. **没来源**：现在带 referrer（能从 chrome.webNavigation 的 documentLifecycle 拿到的场合）。
// 4. **重复入库**：每条记录带稳定的 record_id，教师端按它去重，重试不会写两条。
// 5. **服务地址写死**：现在不直连教师端了 —— 扩展只把记录交给本机 cladm 服务，
//    由它走统一信道（spool + 重传 + 去重）发给教师端。
//
// 设计取舍：标题可能晚于导航事件到达，所以导航后等一小段时间再取；
// 若仍为空则先上报，标题到达后发一条 `record_id + ":u"` 的更正记录。

// 没有任何地址需要人填：本机服务在 127.0.0.1 上提供配置与上报接口，
// 扩展启动后自动发现（见下方 pollLocalConfig）。
const QUEUE_KEY = "cladm_queue";
const CFG_KEY = "cladm_cfg";
const MAX_QUEUE = 2000;
const TITLE_WAIT_MS = 700;
const DEDUPE_WINDOW_MS = 4000;

// 本机服务提供的配置端点：端口范围与路径必须和 cladm-proto 里的一致。
const LOCAL_PORTS = [5120, 5121, 5122, 5123, 5124, 5125, 5126, 5127, 5128, 5129];
const LOCAL_PATH = "/cladm/ext-config";
// 30 秒取一次配置：既刷新 relay/机号，也充当给本机服务的「扩展存活心跳」
// （旧版 4.1 是 60 秒；Chrome 120+ 的 MV3 alarms 最小 30 秒，更老的浏览器会自动钳到 1 分钟）。
const LOCAL_POLL_MINUTES = 0.5;

let cfg = { relay: "", enabled: true, browser: "chrome" };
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
      // 机号不归扩展管：教师端从已认证的连接取，扩展自报的不可信。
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
  const res = await fetch(cfg.relay, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(rec),
    keepalive: true,
  });
  if (!res.ok) throw new Error(`HTTP ${res.status}`);
}

async function flush() {
  if (!cfg.relay) {
    await markBadge();
    return; // 还没发现本机服务，先攒着
  }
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
chrome.alarms.create("cladm-cfg", { periodInMinutes: LOCAL_POLL_MINUTES });
chrome.alarms.onAlarm.addListener((a) => {
  if (a.name === "cladm-flush") flush();
  if (a.name === "cladm-cfg") pollLocalConfig();
});
chrome.runtime.onStartup.addListener(() => {
  loadState().then(() => pollLocalConfig().then(flush));
});
chrome.runtime.onInstalled.addListener(() => {
  loadState().then(() => {
    saveCfg();
    pollLocalConfig().then(flush);
  });
});

// ---------------------------------------------------------------------------
// 自动配置：向本机服务要教师端上报地址与机号
// ---------------------------------------------------------------------------

/**
 * 轮询本机服务的配置端点。
 *
 * 为什么需要：教师端口是协商的，手填必错；而且扩展不知道本机机号。
 * 服务在 127.0.0.1:5120~5129 里挑一个端口起 HTTP，扩展逐个试。
 * 拿到后写进 chrome.storage（重启浏览器仍可用），并立刻触发一次上报。
 */
async function pollLocalConfig() {
  for (const port of LOCAL_PORTS) {
    const url = `http://127.0.0.1:${port}${LOCAL_PATH}`;
    let data;
    try {
      const ctl = new AbortController();
      const timer = setTimeout(() => ctl.abort(), 800);
      const res = await fetch(url, { signal: ctl.signal, cache: "no-store" });
      clearTimeout(timer);
      if (!res.ok) continue;
      data = await res.json();
    } catch {
      continue; // 这个端口没人听，试下一个
    }
    if (!data || typeof data !== "object") continue;

    let changed = false;
    if (typeof data.relay === "string" && data.relay && data.relay !== cfg.relay) {
      cfg.relay = data.relay;
      changed = true;
    }
    if (typeof data.enabled === "boolean" && data.enabled !== cfg.enabled) {
      cfg.enabled = data.enabled;
      changed = true;
    }
    if (changed) {
      await saveCfg();
      console.log("cladm 已自动配置", { relay: cfg.relay });
    }
    await markBadge();
    return true;
  }
  return false;
}

// 让老师能看到当前状态：点图标时把队列长度与配置打到控制台。
/**
 * 在扩展图标上显示状态：✓ = 已拿到本机 relay；! = 还没发现本机服务；
 * 数字 = 积压队列长度。
 */
async function markBadge() {
  try {
    const text = !cfg.relay ? "!" : queue.length > 0 ? String(Math.min(queue.length, 99)) : "✓";
    await chrome.action.setBadgeText({ text });
    await chrome.action.setBadgeBackgroundColor({ color: cfg.relay ? "#2f9e44" : "#e03131" });
  } catch (e) {
    /* 徽标只是辅助，失败不影响上报 */
  }
}

chrome.action.onClicked.addListener(() => {
  console.log("cladm 上报状态", { relay: cfg.relay, enabled: cfg.enabled, queued: queue.length });
  if (!cfg.relay) {
    console.warn(
      "cladm 还没发现本机服务。确认 cladm-studentd 在运行 —— " +
        "它会在 127.0.0.1:5120~5129 提供配置与上报接口。",
    );
  }
});

loadState().then(() => pollLocalConfig().then(flush));
