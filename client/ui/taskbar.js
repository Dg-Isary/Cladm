// 任务栏停靠条：机号 + 姓名 + 连接状态点。
//
// 位置由 Rust 侧贴到任务栏右端并每 2 秒重新对齐，这里只负责内容。

const { event } = window.__TAURI__ ?? {};

const el = {
  seat: document.getElementById("seat"),
  name: document.getElementById("name"),
  dot: document.getElementById("dot"),
};

(async () => {
  try {
    await event?.listen("overlay", (e) => {
      const seat = e.payload?.seat ?? null;
      // 两位机号是主体，完整主机名放提示
      el.seat.textContent = e.payload?.shortId || seat?.seat_id || "--";
      if (seat?.seat_id) el.seat.title = seat.seat_id;
      el.dot.className = "dot " + (seat ? "ok" : "warn");
    });
    await event?.listen("display-name", (e) => {
      el.name.textContent = (e.payload?.name ?? "").trim();
    });
  } catch (err) {
    console.error("任务栏条订阅失败", err);
  }
})();
