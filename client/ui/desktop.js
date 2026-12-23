// 桌面层信息板（右上角）。
//
// 只做展示：机号、姓名、IP、连接状态、教师文字提示。
// 数据全部来自服务推送：`overlay` 与 `display-name`（以及 `teacher-message`）。

const { event, core } = window.__TAURI__ ?? {};

const el = {
  seat: document.getElementById("seat"),
  name: document.getElementById("name"),
  ip: document.getElementById("ip"),
  hostname: document.getElementById("hostname"),
  dot: document.getElementById("dot"),
  notice: document.getElementById("notice"),
  hint: document.getElementById("hint"),
  hintTrack: document.getElementById("hint-track"),
  hintText: document.getElementById("hint-text"),
  hintCopy: document.getElementById("hint-text-copy"),
};

let noticeTimer = null;

function setText(node, value, fallback = "—") {
  if (!node) return;
  const v = value === undefined || value === null || value === "" ? fallback : String(value);
  if (node.textContent !== v) node.textContent = v;
}

function renderSeat(seat, shortId, connected = true) {
  // 大字显示机号：数字座位号取末两位（st60 → 60）；"Master" 这类没有数字的
  // 显示完整名字（不能截成 "er"）。太长时缩小字号，别撑出卡片。
  const label = shortId || seat?.seat_id || "";
  setText(el.seat, label, "--");
  el.seat.classList.toggle("long", label.length > 2);
  if (seat?.seat_id) el.seat.title = seat.seat_id;
  setText(el.ip, seat?.ip, "—");
  setText(el.hostname, seat?.hostname, "—");
  // 本机先显示（local）时还没连上服务：点是灰的，别误报"已连上服务"。
  const ok = connected && !!seat;
  el.dot.className = "dot " + (ok ? "ok" : "warn");
  el.dot.title = ok ? "已连上服务" : "尚未连上服务（显示的是本机信息）";
}

/** 常驻提示：教师端策略里带，一直显示；清空就隐藏。
 *  占满下部区域、向上连续滚动，支持多行文本（换行保留）。
 *  `enabled === false`（教师端「信息条总开关」关）时无条件隐藏。 */
function renderHint(hint, enabled = true) {
  if (!el.hint) return;
  const h = enabled === false ? "" : String(hint ?? "").replace(/\r\n?/g, "\n").trim();
  if (el.hint.dataset.text === h) return;
  el.hint.dataset.text = h;
  el.hint.hidden = h === "";
  if (!h) return;
  // 多行：保留换行；上下各放一份相同文本 → 平移到 -50% 正好接上，无缝循环
  el.hintText.textContent = h;
  el.hintCopy.textContent = h;
  requestAnimationFrame(() => {
    const one = el.hintText.scrollHeight || 1;
    // 匀速：每秒约 30px（行高随字号变，长文本时长相应变长）
    const dur = Math.max(4, Math.round(one / 30));
    el.hintTrack.style.animationDuration = `${dur}s`;
  });
}

function renderName(name) {
  const n = (name || "").trim();
  if (n) {
    el.name.textContent = n;
    el.name.classList.remove("pending");
  } else {
    el.name.textContent = "未点名";
    el.name.classList.add("pending");
  }
}

function showNotice(text, timeoutSecs) {
  if (!text) return;
  el.notice.textContent = text;
  el.notice.hidden = false;
  if (noticeTimer) clearTimeout(noticeTimer);
  const ms = Math.max(3, Number(timeoutSecs) || 30) * 1000;
  noticeTimer = setTimeout(() => {
    el.notice.hidden = true;
  }, ms);
}

(async () => {
  try {
    await event?.listen("overlay", (e) => {
      renderSeat(e.payload?.seat ?? null, e.payload?.shortId, !e.payload?.local);
      renderHint(e.payload?.overlay?.hint, e.payload?.overlay?.hint_enabled !== false);
    });
    await event?.listen("display-name", (e) => renderName(e.payload?.name));
    await event?.listen("teacher-message", (e) =>
      showNotice(e.payload?.text, e.payload?.timeoutSecs),
    );
    // 教师端策略下发的信息条文字外观（深色/浅色/固定颜色/炫彩）
    await event?.listen("appearance-changed", (e) => {
      CLADM_APPEARANCE.apply("desktop", e.payload ?? {});
    });

    // 服务可能在页面加载完之前就推过一次（那时监听还没注册，事件已丢失）。
    // 主动补拉一次，否则会一直显示 "--"。
    const snap = await core?.invoke("overlay_state");
    if (snap) {
      renderSeat(snap.seat ?? null, snap.shortId, !snap.local);
      renderHint(snap.overlay?.hint, snap.overlay?.hint_enabled !== false);
      if (snap.name !== undefined) renderName(snap.name);
      if (snap.appearance) CLADM_APPEARANCE.apply("desktop", snap.appearance);
    }
  } catch (err) {
    console.error("桌面层订阅失败", err);
  }
})();
