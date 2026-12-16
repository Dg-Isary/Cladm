// 任务栏停靠条：机号 + 姓名 + 连接状态点。
//
// 位置由 Rust 侧贴到任务栏右端并每 2 秒重新对齐，这里只负责内容。

const { event, core } = window.__TAURI__ ?? {};

const el = {
  seat: document.getElementById("seat"),
  name: document.getElementById("name"),
  dot: document.getElementById("dot"),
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

(async () => {
  try {
    await event?.listen("overlay", (e) => {
      renderSeat(e.payload?.seat ?? null, e.payload?.shortId, !e.payload?.local);
    });
    await event?.listen("display-name", (e) => renderName(e.payload?.name));

    // 补拉：服务可能在页面加载完之前就推过，那时监听还没注册。
    const snap = await core?.invoke("overlay_state");
    if (snap) {
      renderSeat(snap.seat ?? null, snap.shortId, !snap.local);
      if (snap.name !== undefined) renderName(snap.name);
    }
  } catch (err) {
    console.error("任务栏条订阅失败", err);
  }
})();

// 文字颜色设置（深色 / 浅色 / 固定颜色 / 炫彩）。
// 保存后 Rust 广播 appearance-changed，所有信息条窗口一起刷新。
(async () => {
  try {
    CLADM_APPEARANCE.apply("taskbar", await CLADM_APPEARANCE.load());
    await event?.listen("appearance-changed", (e) => {
      CLADM_APPEARANCE.apply("taskbar", e.payload ?? {});
    });
  } catch (err) {
    console.error("任务栏条外观设置失败", err);
  }
})();
