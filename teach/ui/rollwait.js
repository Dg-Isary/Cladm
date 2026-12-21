// 教师端「等待签到」窗口。
//
// 老师点「点名」后由 Rust 侧拉起本窗口（label = rollwait）。轮询 roll_wait_state：
//   roster  应到名单（姓名 + 班级）
//   pending 学生已选中、等老师确认（座位号）
//   signed  已确认 / 已签到（座位号）
//
// 交互：
// * 学生一选中，对应姓名卡「亮起」并显示座位号；
// * 点亮起的卡 = 确认该学生（学生端随即自动退出点名窗口）；
// * 「一键确认全部」= 确认当前所有待确认的选择（确认的总开关）；
// * 「自动确认（总开关）」打开后由服务端在学生选中的瞬间直接确认；
// * 「关闭窗口」后可在「座位」页按座位卡逐一确认（待确认：名字 [确认] [退回]）。

const { core } = window.__TAURI__ ?? {};
const invoke = (cmd, args) => core.invoke(cmd, args ?? {});

// JS 报错 / 未处理异常 → 写进教师端日志（窗口空白时能看出是不是脚本挂了）。
window.addEventListener("error", (e) => {
  try {
    invoke("rollwait_diag", { msg: `JS错误: ${e.message} @ ${e.filename}:${e.lineno}` });
  } catch (_) {}
});
window.addEventListener("unhandledrejection", (e) => {
  try {
    invoke("rollwait_diag", { msg: `未处理异常: ${e.reason}` });
  } catch (_) {}
});

const el = {
  title: document.getElementById("rw-title"),
  sub: document.getElementById("rw-sub"),
  dot: document.getElementById("rw-dot"),
  grid: document.getElementById("rw-grid"),
  auto: document.getElementById("rw-auto"),
  all: document.getElementById("rw-all"),
  allEnd: document.getElementById("rw-all-end"),
  reroll: document.getElementById("rw-reroll"),
  rerollN: document.getElementById("rw-reroll-n"),
  end: document.getElementById("rw-end"),
  close: document.getElementById("rw-close"),
  msg: document.getElementById("rw-msg"),
  signedN: document.getElementById("rw-signed-n"),
  pendN: document.getElementById("rw-pend-n"),
  totalN: document.getElementById("rw-total-n"),
  onlineN: document.getElementById("rw-online-n"),
  pendBtnN: document.getElementById("rw-pending-n"),
};

let lastSig = "";
let lastState = null;
let autoTouched = false;

function esc(v) {
  return String(v ?? "").replace(/[&<>"']/g, (c) => ({
    "&": "&amp;",
    "<": "&lt;",
    ">": "&gt;",
    '"': "&quot;",
    "'": "&#39;",
  }[c]));
}

/** 把 roster / pending / signed 合成一张列表：每个人一条（姓名、班级、状态、座位号）。 */
function buildEntries(st) {
  const roster = st.roster || [];
  const pending = st.pending || [];
  const signed = st.signed || [];
  const pendByName = new Map(pending.map((p) => [p.name, p]));
  const signedByName = new Map(signed.map((s) => [s.name, s]));
  const listed = new Set();
  const out = [];
  for (const r of roster) {
    listed.add(r.name);
    const p = pendByName.get(r.name);
    const s = signedByName.get(r.name);
    if (s) out.push({ name: r.name, cls: r.class, state: "signed", seat: s.seat });
    else if (p) out.push({ name: r.name, cls: r.class, state: "pending", seat: p.seat });
    else out.push({ name: r.name, cls: r.class, state: "idle", seat: "" });
  }
  // 不在名单里的（手写姓名模式 / 插班生）
  for (const p of pending) {
    if (listed.has(p.name)) continue;
    listed.add(p.name);
    out.push({ name: p.name, cls: "", state: "pending", seat: p.seat });
  }
  for (const s of signed) {
    if (listed.has(s.name)) continue;
    listed.add(s.name);
    out.push({ name: s.name, cls: "", state: "signed", seat: s.seat });
  }
  return out;
}

function render(st) {
  const entries = buildEntries(st);
  const active = !!st.active;
  const pendingN = (st.pending || []).length;
  el.dot.className = "rw-dot " + (active ? "live" : "");
  el.title.textContent = "等待签到";
  el.sub.textContent =
    `第 ${st.sessionId || 0} 次点名 · ` +
    (active ? "进行中：点亮的名字 = 学生已选中，点一下确认" : "本次点名已结束");
  el.signedN.textContent = String((st.signed || []).length);
  el.pendN.textContent = String(pendingN);
  el.totalN.textContent = String(entries.length);
  el.onlineN.textContent = String(st.online ?? 0);
  el.pendBtnN.textContent = String(pendingN);
  el.all.disabled = !active || pendingN === 0;
  el.allEnd.disabled = !active;
  el.end.disabled = !active;
  {
    // 未点名机器 = 当前在线座位 −（待确认 ∪ 已签到）。已选中待确认的只差老师点确认，不重弹。
    const doneSeats = new Set([
      ...(st.pending || []).map((p) => p.seat),
      ...(st.signed || []).map((s) => s.seat),
    ]);
    const unfinished = (st.onlineSeats || []).filter((s) => s && !doneSeats.has(s));
    if (el.rerollN) el.rerollN.textContent = String(unfinished.length);
    if (el.reroll) el.reroll.disabled = !active || unfinished.length === 0;
  }

  if (!autoTouched) el.auto.checked = !!st.autoConfirm;

  const sig = JSON.stringify([
    st.sessionId,
    active,
    st.onlineSeats || [],
    entries.map((e) => [e.name, e.state, e.seat]),
  ]);
  if (sig === lastSig) return;
  lastSig = sig;

  if (!entries.length) {
    el.grid.innerHTML = `<div class="rw-empty">${
      active
        ? "等待学生选择姓名…"
        : "本次点名没有名单（手写姓名模式下学生提交后也会显示在这里）"
    }</div>`;
    return;
  }
  el.grid.innerHTML = entries
    .map((e) => {
      const cls = e.state === "pending" ? "pending" : e.state === "signed" ? "signed" : "idle";
      const seat = e.state === "idle" ? "" : `座位 ${esc(e.seat)}`;
      const badge =
        e.state === "pending" ? "待确认 · 点我确认" : e.state === "signed" ? "已签到" : "未签到";
      const title =
        e.state === "pending" ? `点击确认「${e.name}」（座位 ${e.seat}）` : e.name;
      // 姓名/班级里如果带换行、空行（导入的名单常见），统一折成单个空格 ——
      // 否则多出来的空白行会把班级名顶到卡片外面去。空班级就不渲染那一行。
      const nameText = String(e.name ?? "").replace(/\s+/g, " ").trim();
      const clsText = String(e.cls ?? "").replace(/\s+/g, " ").trim();
      return `<div class="rw-item ${cls}" data-seat="${esc(e.state === "pending" ? e.seat : "")}" title="${esc(title)}">
        <div class="rw-name">${esc(nameText)}</div>
        <div class="rw-subline">
          <span class="rw-seat">${seat}</span>
          <span class="rw-badge">${badge}</span>
        </div>
        ${clsText ? `<div class="rw-class">${esc(clsText)}</div>` : ""}
      </div>`;
    })
    .join("");
}

let polling = false;
let pollErrs = 0;
async function poll() {
  if (polling) return;
  polling = true;
  try {
    const st = await invoke("roll_wait_state");
    lastState = st;
    render(st);
  } catch (e) {
    // 窗口刚创建、命令还没就绪时忽略
    if (pollErrs < 3) {
      pollErrs += 1;
      try {
        invoke("rollwait_diag", { msg: `poll 失败: ${e}` });
      } catch (_) {}
    }
  } finally {
    polling = false;
  }
}

el.grid.addEventListener("click", async (ev) => {
  const it = ev.target.closest(".rw-item.pending");
  if (!it) return;
  const seat = it.dataset.seat;
  if (!seat) return;
  try {
    const r = await invoke("confirm_roll", { seat });
    el.msg.textContent = r?.ok
      ? `已确认：${r.name}（座位 ${seat}）`
      : `「${r?.name ?? ""}」已被占，已退回该学生`;
    poll();
  } catch (e) {
    el.msg.textContent = `确认失败: ${e}`;
  }
});

el.all.addEventListener("click", async () => {
  try {
    const r = await invoke("confirm_all_roll");
    el.msg.textContent =
      `一键确认：${r.confirmed} 人` +
      ((r.failed || []).length ? `，${r.failed.length} 个失败` : "");
    poll();
  } catch (e) {
    el.msg.textContent = `一键确认失败: ${e}`;
  }
});

// 一键确认全部待确认的，然后直接结束本次点名。
// 有确认失败的（例如该座位名字刚被别人占了）不结束，让老师先处理冲突。
el.allEnd.addEventListener("click", async () => {
  try {
    const r = await invoke("confirm_all_roll");
    const failed = (r?.failed || []).length;
    if (failed > 0) {
      el.msg.textContent = `一键确认：${r.confirmed} 人，${failed} 个失败 —— 未结束点名，请先处理失败项`;
      poll();
      return;
    }
    const e = await invoke("end_rollcall");
    el.msg.textContent =
      `一键确认 ${r?.confirmed ?? 0} 人并结束点名` +
      (e?.ended ? `（已通知 ${e.sent ?? 0} 台关闭弹窗）` : "（点名已不在进行中）");
    poll();
  } catch (e) {
    el.msg.textContent = `一键确认并结束失败: ${e}`;
  }
});

// 结束本次点名：学生端弹窗关闭、本窗口隐藏（主界面的「结束点名」同一命令）。
el.end.addEventListener("click", async () => {
  try {
    const e = await invoke("end_rollcall");
    el.msg.textContent = e?.ended
      ? `已结束点名（通知 ${e.sent ?? 0} 台关闭弹窗）`
      : "当前没有进行中的点名";
    poll();
  } catch (e) {
    el.msg.textContent = `结束点名失败: ${e}`;
  }
});

// 单独对未点名机器重新弹点名窗口（沿用当前场次，已签到的不会被打扰）。
el.reroll.addEventListener("click", async () => {
  try {
    const r = await invoke("reroll_unfinished");
    const targets = Array.isArray(r.targets) ? r.targets : [];
    const shown = targets.slice(0, 8).join("、") + (targets.length > 8 ? "…" : "");
    el.msg.textContent =
      `已对 ${r.sent ?? 0} 台未点名的在线机器重新弹窗` +
      (shown ? `（${shown}）` : "") +
      `（在线 ${r.online ?? 0} 台；待确认 ${r.pending ?? 0}、已签到 ${r.signed ?? 0} 不动）`;
    poll();
  } catch (e) {
    el.msg.textContent = `重新点名失败: ${e}`;
  }
});

el.auto.addEventListener("change", async () => {
  autoTouched = true;
  const on = el.auto.checked;
  try {
    await invoke("set_roll_auto_confirm", { on });
    el.msg.textContent = on
      ? "自动确认已打开：学生一选中就确认"
      : "自动确认已关闭：老师逐个确认";
  } catch (e) {
    el.msg.textContent = `设置失败: ${e}`;
  }
  autoTouched = false;
  poll();
});

el.close.addEventListener("click", async () => {
  try {
    await invoke("hide_roll_wait");
  } catch (e) {
    console.error(e);
  }
});



window.addEventListener("focus", poll);
setInterval(poll, 600);
poll();
