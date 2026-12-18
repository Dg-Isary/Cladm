// 点名窗口。
//
// 交互流程（老师确认制）：
//   1. 名单模式先只显示「姓氏」分组；点姓氏 → 展开这个姓的全名。
//   2. 点一个名字 = **选中**（还不算签到），界面显示"等老师确认"。
//   3. 老师确认前，再点一次同一个名字 = 取消选择，回到可选状态。
//   4. 老师在教师端点确认 → 显示"老师已确认"；被退回 → 显示原因并可重选。
//
// 手写模式：写/识别出姓名后提交 = 选中，同样等老师确认。
//
// 为什么先显示姓氏：名单上了屏，全班都能看到所有名字；按姓氏分组后
// 只暴露姓氏，学生找到自己的姓再展开，更不容易被代点或抄名字。

const { event, core } = window.__TAURI__ ?? {};

const el = {
  body: document.body,
  seat: document.getElementById("rc-seat"),
  title: document.getElementById("rc-title"),
  count: document.getElementById("rc-count"),
  pick: document.getElementById("rc-pick"),
  typed: document.getElementById("rc-typed"),
  search: document.getElementById("rc-search"),
  clear: document.getElementById("rc-clear"),
  crumb: document.getElementById("rc-crumb"),
  crumbText: document.getElementById("rc-crumb-text"),
  back: document.getElementById("rc-back"),
  list: document.getElementById("rc-list"),
  empty: document.getElementById("rc-empty"),
  name: document.getElementById("rc-name"),
  typedHint: document.getElementById("rc-typed-hint"),
  submit: document.getElementById("rc-submit"),
  hint: document.getElementById("rc-hint"),
  cancel: document.getElementById("rc-cancel"),
};

let names = [];
let sessionId = 0;
let mode = "pick";
/** 当前选中的名字（null = 还没选 / 已取消）。 */
let selected = null;
/** 老师已确认。 */
let confirmed = false;
/** 当前展开的姓氏（null = 只显示姓氏）。 */
let surname = null;
/** 老师退回的原因（显示在提示里）。 */
let rejected = "";

function surnameOf(name) {
  const n = String(name || "").trim();
  return n ? [...n][0] : "?";
}

function groupBySurname() {
  const map = new Map();
  for (const n of names) {
    const s = surnameOf(n);
    if (!map.has(s)) map.set(s, []);
    map.get(s).push(n);
  }
  return map;
}

function makeChip(text, onClick, picked) {
  const b = document.createElement("button");
  b.type = "button";
  b.className = "chip" + (picked ? " picked" : "");
  b.textContent = text;
  b.addEventListener("click", onClick);
  return b;
}

function renderPick() {
  const q = el.search.value.trim().toLowerCase();

  if (!surname) {
    // 第一层：只显示姓氏。
    const map = groupBySurname();
    const keys = [...map.keys()].filter((k) => !q || k.toLowerCase().includes(q));
    el.list.innerHTML = "";
    for (const s of keys) {
      el.list.appendChild(
        makeChip(`${s}（${map.get(s).length}）`, () => {
          surname = s;
          el.search.value = "";
          renderPick();
        }),
      );
    }
    el.empty.hidden = keys.length > 0;
    el.count.textContent = names.length ? `${names.length} 人` : "";
    if (el.crumb) el.crumb.hidden = true;
    return;
  }

  // 第二层：这个姓的全名。
  const all = groupBySurname().get(surname) || [];
  const shown = q ? all.filter((n) => n.toLowerCase().includes(q)) : all;
  el.list.innerHTML = "";
  for (const name of shown) {
    el.list.appendChild(
      makeChip(
        selected === name ? `${name}（已选，再点取消）` : name,
        () => onNameClick(name),
        selected === name,
      ),
    );
  }
  el.empty.hidden = shown.length > 0;
  el.count.textContent = `${shown.length}/${all.length}`;
  if (el.crumb) el.crumb.hidden = false;
  if (el.crumbText) el.crumbText.textContent = `姓氏「${surname}」`;
}

function setTitleAndHint(title, hint) {
  if (el.title) el.title.textContent = title;
  if (el.hint && hint !== undefined) el.hint.textContent = hint;
}

async function onNameClick(name) {
  if (confirmed) return;
  if (selected === name) {
    // 老师确认前，再点一次 = 取消选择。
    await cancelSelection();
    return;
  }
  await selectName(name);
}

async function selectName(name) {
  selected = name;
  rejected = "";
  setTitleAndHint("等老师确认…", `已选择「${name}」；再点一次可以取消`);
  renderPick();
  try {
    await core.invoke("pick_name", { sessionId, name });
  } catch (e) {
    selected = null;
    setTitleAndHint("请选择你的姓名", "提交失败，请重试");
    renderPick();
    console.error(e);
  }
}

async function cancelSelection() {
  selected = null;
  setTitleAndHint("请选择你的姓名", "已取消，请重新选择");
  renderPick();
  try {
    await core.invoke("unpick_name", { sessionId });
  } catch (e) {
    console.error(e);
  }
}

function submitTyped() {
  if (confirmed) return;
  const name = el.name.value.trim();
  if (!name) {
    el.typedHint.textContent = "请先写下姓名";
    el.name.focus();
    return;
  }
  const inList = names.some((n) => n === name);
  selected = name;
  rejected = "";
  el.typedHint.textContent = inList ? "已在名单中，等老师确认" : "不在名单中，等老师确认";
  setTitleAndHint("等老师确认…", `已提交「${name}」；可再改后重新提交`);
  selectName(name);
}

function start(payload) {
  sessionId = payload.sessionId ?? 0;
  names = Array.isArray(payload.names) ? payload.names : [];
  mode = payload.mode === "typed" ? "typed" : "pick";
  selected = null;
  confirmed = false;
  surname = null;
  rejected = "";

  el.body.classList.remove("done");
  const isTyped = mode === "typed";
  el.pick.hidden = isTyped;
  el.typed.hidden = !isTyped;
  el.cancel.hidden = isTyped;

  if (isTyped) {
    setTitleAndHint("请写下你的姓名", "写好后提交，等老师确认");
  } else {
    setTitleAndHint("请选择你的姓氏", "点姓氏展开全名，再点自己的名字");
  }

  el.search.value = "";
  el.name.value = "";
  el.typedHint.textContent = "";

  if (isTyped) {
    el.name.focus();
    inkInit();
  } else {
    el.search.focus();
    renderPick();
  }
}

el.search.addEventListener("input", renderPick);
el.clear.addEventListener("click", () => {
  el.search.value = "";
  el.search.focus();
  renderPick();
});
el.back?.addEventListener("click", () => {
  surname = null;
  el.search.value = "";
  renderPick();
});
el.name.addEventListener("keydown", (e) => {
  if (e.key === "Enter") submitTyped();
});
el.submit.addEventListener("click", submitTyped);

el.cancel.addEventListener("click", async () => {
  if (confirmed) return;
  setTitleAndHint("已上报：名单中未找到", "老师会看到这条记录");
  try {
    await core.invoke("dismiss_rollcall", { sessionId });
  } catch (e) {
    console.error(e);
  }
});

// ---------------------------------------------------------------------------
// 手写板：用鼠标/触控在 canvas 上写 → Windows 内置手写识别 → 候选字
// ---------------------------------------------------------------------------
const inkEl = document.getElementById("rc-ink");
const inkHint = document.getElementById("rc-ink-hint");
const candsEl = document.getElementById("rc-cands");
let inkStrokes = [];
let inkCur = null;
let inkDrawing = false;

function inkDpr() {
  return window.devicePixelRatio || 1;
}

function inkInit() {
  if (!inkEl) return;
  const r = inkEl.getBoundingClientRect();
  const dpr = inkDpr();
  inkEl.width = Math.max(300, Math.round(r.width * dpr));
  inkEl.height = Math.max(160, Math.round(r.height * dpr));
  inkStrokes = [];
  if (candsEl) candsEl.innerHTML = "";
  if (inkHint) inkHint.textContent = "";
  inkRedraw();
}

function inkRedraw() {
  if (!inkEl) return;
  const ctx = inkEl.getContext("2d");
  const dpr = inkDpr();
  ctx.save();
  ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
  ctx.clearRect(0, 0, inkEl.width / dpr, inkEl.height / dpr);
  ctx.lineWidth = 4;
  ctx.lineCap = "round";
  ctx.lineJoin = "round";
  ctx.strokeStyle = getComputedStyle(document.body).color || "#0f172a";
  for (const s of inkStrokes) {
    if (!s.length) continue;
    ctx.beginPath();
    ctx.moveTo(s[0][0], s[0][1]);
    for (let i = 1; i < s.length; i++) ctx.lineTo(s[i][0], s[i][1]);
    if (s.length === 1) ctx.lineTo(s[0][0] + 0.1, s[0][1] + 0.1);
    ctx.stroke();
  }
  ctx.restore();
}

function inkPoint(e) {
  const r = inkEl.getBoundingClientRect();
  return [
    Math.round((e.clientX - r.left) * 10) / 10,
    Math.round((e.clientY - r.top) * 10) / 10,
  ];
}

if (inkEl) {
  inkEl.addEventListener("pointerdown", (e) => {
    if (confirmed) return;
    e.preventDefault();
    try {
      inkEl.setPointerCapture(e.pointerId);
    } catch {}
    inkDrawing = true;
    inkCur = [inkPoint(e)];
    inkStrokes.push(inkCur);
    inkRedraw();
  });
  inkEl.addEventListener("pointermove", (e) => {
    if (!inkDrawing || !inkCur) return;
    inkCur.push(inkPoint(e));
    inkRedraw();
  });
  const endStroke = (e) => {
    if (!inkDrawing) return;
    inkDrawing = false;
    inkCur = null;
    try {
      inkEl.releasePointerCapture(e.pointerId);
    } catch {}
  };
  inkEl.addEventListener("pointerup", endStroke);
  inkEl.addEventListener("pointercancel", endStroke);
}

document.getElementById("rc-ink-clear")?.addEventListener("click", inkInit);

document.getElementById("rc-ink-recognize")?.addEventListener("click", async () => {
  const strokes = inkStrokes.filter((s) => s.length > 1);
  if (!strokes.length) {
    if (inkHint) inkHint.textContent = "先在板上写字";
    return;
  }
  if (inkHint) inkHint.textContent = "识别中…";
  try {
    const cands = await core.invoke("ink_recognize", { strokes });
    if (candsEl) {
      candsEl.innerHTML = "";
      for (const c of cands) {
        const b = document.createElement("button");
        b.type = "button";
        b.className = "chip";
        b.textContent = c;
        b.addEventListener("click", () => {
          el.name.value = (el.name.value || "") + c;
          el.name.focus();
          if (inkHint) inkHint.textContent = `已选：${c}`;
        });
        candsEl.appendChild(b);
      }
    }
    if (inkHint) inkHint.textContent = cands.length ? "点候选字填进名字" : "没识别出字";
  } catch (e) {
    if (inkHint) inkHint.textContent = String(e);
  }
});

(async () => {
  try {
    await event?.listen("rollcall-start", (e) => start(e.payload ?? {}));
    await event?.listen("rollcall-stop", () => {
      if (!confirmed) setTitleAndHint("本轮点名已结束", "老师已结束本轮点名");
      el.list.innerHTML = "";
      el.empty.hidden = true;
    });
    // 老师的决定：确认 / 退回。
    await event?.listen("roll-confirm", (e) => {
      const p = e.payload ?? {};
      if (p.ok) {
        confirmed = true;
        selected = p.name || selected;
        el.body.classList.add("done");
        setTitleAndHint("老师已确认，谢谢", p.name ? `已记录：${p.name}` : "");
        if (el.typedHint) el.typedHint.textContent = "老师已确认";
        renderPick();
        // 老师确认了 → 窗口自动退出：先让人看完"已确认"，再隐藏窗口。
        // （界面侧兜底；bridge 收到 RollConfirm{ok:true} 也会在 1.5s 后隐藏。）
        setTimeout(() => {
          try {
            core?.invoke?.("hide_rollcall_window");
          } catch (err) {
            console.error(err);
          }
        }, 1500);
      } else {
        selected = null;
        rejected = p.reason || "";
        setTitleAndHint("老师没有确认，请重新选择", rejected || "请重新选择");
        renderPick();
      }
    });
    await event?.listen("overlay", (e) => {
      const seat = e.payload?.seat;
      if (seat?.seat_id) el.seat.textContent = seat.seat_id;
    });
    const current = await core.invoke("rollcall_state");
    if (current?.names || current?.mode) start(current);
  } catch (e) {
    console.error("点名窗口订阅失败", e);
    el.hint.textContent = "初始化失败";
  }
})();
