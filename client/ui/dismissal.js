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
let nearTip = "请立即停止操作，准备离开";

function modeLabel(mode) {
  return mode === "restart" ? "重启" : "关机";
}

function paint() {
  el.count.textContent = String(remaining);
  el.lineSeconds.textContent = String(remaining);
  el.count.classList.toggle("urgent", remaining <= 5);
  if (remaining <= 5) {
    el.tip.textContent = nearTip;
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
  // kind：空/dismissal = 下课关机/重启；netdown = 断网超时重启警告；uninstall = 卸载学生端重启警告；
  // extlost = 扩展被停用/卸载，教师端策略惩罚：extlost=重启整机；extlost_browser=重启浏览器；
  // extlost_warn=仅屏幕警告（不重启）。共用这一个全屏倒计时窗，只是文案不同。
  const kind = info.kind || "dismissal";
  const extKind = kind === "extlost" || kind === "extlost_browser" || kind === "extlost_warn";
  const netcfgKind = kind === "netcfg" || kind === "netcfg_warn";
  const warn = kind === "netdown" || kind === "uninstall" || extKind || netcfgKind;

  el.body.classList.remove("fired", "cancelled");
  el.body.dataset.mode = mode;
  el.body.dataset.kind = kind;

  if (kind === "netdown") {
    el.badge.textContent = "断网";
    el.title.textContent = "网络已断开";
    el.tip.textContent = "倒计时结束后将自动重启本机，请立即检查网线 / 网络";
    nearTip = "请立即保存正在编辑的内容，本机即将重启";
  } else if (kind === "uninstall") {
    el.badge.textContent = "卸载";
    el.title.textContent = "正在卸载 cladm";
    el.tip.textContent = "倒计时结束后将自动重启本机；如需取消卸载请联系老师";
    nearTip = "请立即保存正在编辑的内容，本机即将重启";
  } else if (extKind) {
    el.badge.textContent = "扩展";
    el.title.textContent = "扩展已停用或卸载";
    if (kind === "extlost_browser") {
      el.tip.textContent = "检测到浏览器扩展被停用或卸载，倒计时结束后将自动重启浏览器；重新启用扩展可取消";
      nearTip = "请立即保存正在编辑的内容，浏览器即将重启";
    } else if (kind === "extlost_warn") {
      el.tip.textContent = "检测到浏览器扩展被停用或卸载：仅警告，不会自动重启；请立即重新启用扩展";
      nearTip = "请立即重新启用浏览器扩展";
    } else {
      el.tip.textContent = "检测到浏览器扩展被停用或卸载，倒计时结束后将自动重启本机；重新启用扩展可取消";
      nearTip = "请立即保存正在编辑的内容，本机即将重启";
    }
  } else if (netcfgKind) {
    el.badge.textContent = "网络";
    el.title.textContent = "网络配置已更改";
    if (kind === "netcfg_warn") {
      el.tip.textContent = "当前 IP 不在教师端允许的网段内：仅警告并上报教师端，不会自动重启；请恢复原网络配置";
      nearTip = "请立即恢复老师要求的网络设置";
    } else {
      el.tip.textContent = "当前 IP 不在教师端允许的网段内，倒计时结束后将自动重启本机；恢复原网络配置可取消";
      nearTip = "请立即保存正在编辑的内容，本机即将重启";
    }
  } else {
    el.badge.textContent = modeLabel(mode);
    el.title.textContent = "下课了";
    el.tip.textContent = "请收拾好物品，按顺序离开教室";
    nearTip = "请立即停止操作，准备离开";
  }
  el.lineMode.textContent = modeLabel(mode);
  if (kind === "extlost_warn") el.lineMode.textContent = "警告";
  else if (kind === "extlost_browser") el.lineMode.textContent = "重启浏览器";
  else if (kind === "netcfg_warn") el.lineMode.textContent = "警告";

  const ord = Number(info.ordinal ?? 0);
  const total = Number(info.total ?? 0);
  el.order.textContent = !warn && total > 0 ? `本机排队序号：第 ${ord + 1} / ${total} 位` : "";

  el.reason.textContent = info.reason ?? "";

  remaining = seconds;
  paint();
  stopTimer();
  timer = setInterval(tick, 1000);
}

function cancel() {
  stopTimer();
  const kind = el.body.dataset.kind || "dismissal";
  el.body.classList.add("cancelled");
  el.title.textContent =
    kind === "netdown"
      ? "已取消重启"
      : kind === "uninstall"
        ? "卸载已取消"
        : extKind
          ? "已取消扩展惩罚"
          : netcfgKind
            ? "已取消网络配置惩罚"
          : "下课已取消";
  el.tip.textContent =
    kind === "netdown"
      ? "网络已恢复，无需重启"
      : extKind
        ? "扩展已恢复启用，或老师已关闭该策略"
        : netcfgKind
          ? "网络配置已恢复，或老师已关闭该策略"
        : kind === "dismissal"
          ? "老师已取消本次下课"
          : "";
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
