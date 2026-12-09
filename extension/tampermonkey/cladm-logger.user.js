// ==UserScript==
// @name         cladm 浏览记录上报（油猴版）
// @namespace    cladm.local
// @version      1.0
// @description  上报本机浏览的链接与标题到教师端。需要 Tampermonkey。
// @match        *://*/*
// @grant        GM_xmlhttpRequest
// @connect      *
// @run-at       document-idle
// ==/UserScript==

(function () {
  "use strict";

  // 教师端端口是**协商**的（不是固定 5100），所以这里留空：
  // 正常情况下由本机服务的配置端点自动下发（见下方 pollLocalConfig）。
  // 服务没起来时才需要手填，形如 http://10.0.0.2:2198/log。
  let SERVER = "";
  let seatId = "";
  const QUEUE_KEY = "cladm_tm_queue";
  const DEDUPE_MS = 4000;

  // 本机服务提供的配置端点（端口范围与路径必须和 cladm-proto 一致）。
  const LOCAL_PORTS = [5120, 5121, 5122, 5123, 5124, 5125, 5126, 5127, 5128, 5129];
  const LOCAL_PATH = "/cladm/ext-config";

  let lastUrl = "";
  let lastTs = 0;

  /**
   * 向本机服务要教师端上报地址与机号。
   *
   * 必须用 GM_xmlhttpRequest：页面里直接 fetch http://127.0.0.1 会被
   * 混合内容/CORS 拦掉，和上报是同一个道理。
   */
  function pollLocalConfig(done) {
    let idx = 0;
    const tryNext = () => {
      if (idx >= LOCAL_PORTS.length) return done && done(false);
      const port = LOCAL_PORTS[idx++];
      GM_xmlhttpRequest({
        method: "GET",
        url: `http://127.0.0.1:${port}${LOCAL_PATH}`,
        timeout: 800,
        onload: (r) => {
          try {
            const data = JSON.parse(r.responseText);
            if (data && typeof data.server === "string" && data.server) {
              SERVER = data.server;
              if (typeof data.seat_id === "string") seatId = data.seat_id;
              return done && done(true);
            }
          } catch (e) {
            /* 这个端口不是我们的端点，试下一个 */
          }
          tryNext();
        },
        onerror: () => tryNext(),
        ontimeout: () => tryNext(),
      });
    };
    tryNext();
  }

  function hash32(s) {
    let h = 0x811c9dc5;
    for (let i = 0; i < s.length; i++) {
      h ^= s.charCodeAt(i);
      h = Math.imul(h, 0x01000193) >>> 0;
    }
    return h.toString(16);
  }

  function loadQueue() {
    try {
      const raw = localStorage.getItem(QUEUE_KEY);
      return raw ? JSON.parse(raw) : [];
    } catch (e) {
      return [];
    }
  }

  function saveQueue(q) {
    try {
      localStorage.setItem(QUEUE_KEY, JSON.stringify(q.slice(-200)));
    } catch (e) {
      /* 配额满就算了，别打断浏览 */
    }
  }

  function post(rec, cb) {
    // 关键：必须用 GM_xmlhttpRequest。页面里直接 fetch 会被
    // 混合内容拦截（https 页面 → http 接口）和 CORS 双杀。
    GM_xmlhttpRequest({
      method: "POST",
      url: SERVER,
      headers: { "Content-Type": "application/json" },
      data: JSON.stringify(rec),
      timeout: 8000,
      onload: (r) => cb(r.status >= 200 && r.status < 300),
      onerror: () => cb(false),
      ontimeout: () => cb(false),
    });
  }

  function flush() {
    if (!SERVER) return; // 还没拿到地址就先攒着
    const q = loadQueue();
    if (!q.length) return;
    post(q[0], (ok) => {
      if (ok) {
        const rest = loadQueue().slice(1);
        saveQueue(rest);
        flush();
      }
      // 失败就留着，下次页面加载或路由变化再试。
    });
  }

  function report(reason) {
    const url = location.href;
    if (!url || url.startsWith("about:")) return;
    const now = Date.now();
    if (reason !== "title" && url === lastUrl && now - lastTs < DEDUPE_MS) return;
    lastUrl = url;
    lastTs = now;

    // 标题可能还没出来，等一拍再取。
    setTimeout(() => {
      const rec = {
        ts_ms: now,
        url,
        title: document.title || "",
        referrer: document.referrer || "",
        browser: "tampermonkey",
        // 机号由本机服务下发；没拿到时留空，由教师端兜底。
        seat_id: seatId || "",
        tab_id: 0,
        record_id: `${hash32(url)}-${now}`,
      };
      const q = loadQueue();
      q.push(rec);
      saveQueue(q);
      flush();
    }, 600);
  }

  // 先拿配置再开始采集：地址没拿到时记录仍然入队，等地址到了再补传。
  pollLocalConfig(() => {
    report("load");
    flush();
  });
  // 每分钟补一次：教师端换了端口、或服务刚起来，都能自动跟上。
  setInterval(() => pollLocalConfig(() => flush()), 60000);

  // 单页应用路由变化：拦 pushState/replaceState + popstate
  for (const k of ["pushState", "replaceState"]) {
    const orig = history[k];
    history[k] = function () {
      const r = orig.apply(this, arguments);
      report("history");
      return r;
    };
  }
  window.addEventListener("popstate", () => report("history"));
  window.addEventListener("hashchange", () => report("history"));

  // 标题后到时补一条更正（用同样的 record_id 前缀，教师端可合并）
  setTimeout(() => {
    if (document.title) report("title");
  }, 1500);

  // 顺手把积压补传一次
  flush();
})();
