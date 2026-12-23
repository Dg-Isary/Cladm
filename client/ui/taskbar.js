// 任务栏停靠条：机号 + 姓名 + 连接状态点。
//
// 位置由 Rust 侧贴到任务栏右端并每 2 秒重新对齐，这里只负责内容。

const { event, core } = window.__TAURI__ ?? {};

const el = {
  seat: document.getElementById("seat"),
  name: document.getElementById("name"),
  dot: document.getElementById("dot"),
  ticker: document.getElementById("ticker"),
  track: document.getElementById("ticker-track"),
};

function renderSeat(seat, shortId, connected = true) {
  // 数字机号是主体（st60 → 60）；非数字名字（Master）整段显示，不截成 "er"
  const label = shortId || seat?.seat_id || "--";
  el.seat.textContent = label;
  el.seat.classList.toggle("long", label.length > 2);
  if (seat?.seat_id) el.seat.title = seat.seat_id;
  // 本机先显示（local）时还没连上服务：点保持灰色。
  const ok = connected && !!seat;
  el.dot.className = "dot " + (ok ? "ok" : "warn");
}

function renderName(name) {
  el.name.textContent = (name ?? "").trim();
}

/** 常驻提示横幅：在姓名与状态点之间向左连续平移（400px 宽、20px 金色字）。
 *  多行提示在任务栏里折成一行（空白折叠）；留空则隐藏，回到原来的空白。
 *  `enabled === false`（教师端「信息条总开关」关）时无论 hint 有没有文字都隐藏。 */
function renderHint(hint, enabled = true) {
  if (!el.ticker || !el.track) return;
  const text = enabled === false ? "" : String(hint ?? "").replace(/\s+/g, " ").trim();
  if (el.ticker.dataset.text === text) return;
  el.ticker.dataset.text = text;
  el.ticker.hidden = text === "";
  el.track.innerHTML = "";
  if (!text) return;
  // 两份相同文字首尾相接：平移到 -50% 正好接回第二份开头 → 无缝循环
  for (let i = 0; i < 2; i++) {
    const item = document.createElement("span");
    item.className = "ticker-item";
    item.textContent = text;
    el.track.appendChild(item);
  }
  // 匀速：按字数估算宽度（汉字约 1em），每秒约 70px，长文字不会太快
  const dur = Math.max(6, Math.round((text.length * 20) / 70));
  el.track.style.animationDuration = `${dur}s`;
}

(async () => {
  try {
    await event?.listen("overlay", (e) => {
      renderSeat(e.payload?.seat ?? null, e.payload?.shortId, !e.payload?.local);
      renderHint(e.payload?.overlay?.hint, e.payload?.overlay?.hint_enabled !== false);
    });
    await event?.listen("display-name", (e) => renderName(e.payload?.name));
    // 教师端策略下发的信息条文字外观（深色/浅色/固定颜色/炫彩）
    await event?.listen("appearance-changed", (e) => {
      CLADM_APPEARANCE.apply("taskbar", e.payload ?? {});
    });

    // 补拉：服务可能在页面加载完之前就推过，那时监听还没注册。
    const snap = await core?.invoke("overlay_state");
    if (snap) {
      renderSeat(snap.seat ?? null, snap.shortId, !snap.local);
      if (snap.name !== undefined) renderName(snap.name);
      renderHint(snap.overlay?.hint, snap.overlay?.hint_enabled !== false);
      if (snap.appearance) CLADM_APPEARANCE.apply("taskbar", snap.appearance);
    }
  } catch (err) {
    console.error("任务栏条订阅失败", err);
  }
})();
