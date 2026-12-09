// 下课全屏提示。
//
// 后端只负责"到点弹窗"，真正执行关机的是服务进程 —— 所以这里不做任何
// 关闭/取消操作，只把倒计时显示清楚。窗口本身在 Rust 侧阻止了关闭。
//
// 计数用本地时钟自减，不依赖后端再次推送；后端只在开场与取消时发消息。

const { event, core } = window.__TAURI__ ?? {};

const el = {
  body: document.body,
  badge: document.getElementById("badge"),
  title: document.getElementById("title"),
  count: document.getElementById("count"),
  lineSeconds: document.getElementById("line-seconds"),
  lineMode: document.getElementById("line-mode"),
  order: document.getElementById("order"),
  reason: document.getElementById("reason"),
  tip: document.getElementById("tip"),
};

let remaining = 0;
let sessionId = 0;
let timer = null;

function modeLabel(mode) {
  return mode === "restart" ? "重启" : "关机";
}

function paint() {
  el.count.textContent = String(remaining);
  el.lineSeconds.textContent = String(remaining);
  el.count.classList.toggle("urgent", remaining <= 5);
  if (remaining <= 5) {
    el.tip.textContent = "请立即停止操作，准备离开";
  }
}

function tick() {
  if (remaining <= 0) {
    stopTimer();
    el.body.classList.add("fired");
    el.title.textContent = "正在" + modeLabel(el.body.dataset.mode || "shutdown");
    el.count.textContent = "…";
    el.lineSeconds.textContent = "0";
    el.tip.textContent = "请勿操作本机";
    return;
  }
  remaining -= 1;
  paint();
}

function stopTimer() {
  if (timer) {
    clearInterval(timer);
    timer = null;
  }
}

function start(info) {
  sessionId = info.sessionId ?? 0;
  const seconds = Math.max(0, Number(info.seconds ?? 0));
  const mode = info.mode ?? "shutdown";

  el.body.classList.remove("fired", "cancelled");
  el.body.dataset.mode = mode;
  el.badge.textContent = modeLabel(mode);
  el.title.textContent = "下课了";
  el.lineMode.textContent = modeLabel(mode);
  el.tip.textContent = "请收拾好物品，按顺序离开教室";

  const ord = Number(info.ordinal ?? 0);
  const total = Number(info.total ?? 0);
  el.order.textContent = total > 0 ? `本机排队序号：第 ${ord + 1} / ${total} 位` : "";

  el.reason.textContent = info.reason ?? "";

  remaining = seconds;
  paint();
  stopTimer();
  timer = setInterval(tick, 1000);
}

function cancel() {
  stopTimer();
  el.body.classList.add("cancelled");
  el.title.textContent = "下课已取消";
  el.tip.textContent = "老师已取消本次下课";
  el.count.textContent = "—";
}

(async () => {
  try {
    await event?.listen("dismissal", (e) => start(e.payload ?? {}));
    await event?.listen("dismissal-cancelled", () => cancel());

    // 窗口晚于事件就绪时补一次状态
    const current = await core.invoke("dismissal_state");
    if (current && current.sessionId) start(current);
  } catch (e) {
    console.error("下课窗口订阅失败", e);
    el.tip.textContent = "初始化失败";
  }
})();
