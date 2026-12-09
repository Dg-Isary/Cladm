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

  // 改这里就行。教师端端口是**协商**的（不是固定 5100），
  // 具体地址看教师端控制台显示的那一条，形如 http://10.0.0.2:2198/log。
  // 留空则不上报。
  const SERVER = "";
  const QUEUE_KEY = "cladm_tm_queue";
  const DEDUPE_MS = 4000;

  let lastUrl = "";
  let lastTs = 0;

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
        tab_id: 0,
        record_id: `${hash32(url)}-${now}`,
      };
      const q = loadQueue();
      q.push(rec);
      saveQueue(q);
      flush();
    }, 600);
  }

  // 初次加载
  report("load");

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
