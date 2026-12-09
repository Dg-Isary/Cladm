// 点名窗口。
//
// 两种形态由教师发起点名时决定，经 `RollCallStart.mode` 下发：
//   pick  —— 从教师录入的名单里点自己的名字
//   typed —— 弹窗给输入框，学生自己手写姓名
//
// 为什么两种都要：名单模式省事、不易打错；手写模式能覆盖老师还没录名单、
// 借班上课、插班生这些情况。手写时如果不在名单里，仍然允许提交，但会提示
// "不在名单中"，教师端收到的事件里带 `matched=false` 标记。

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
let submitted = false;

function renderPick() {
  const q = el.search.value.trim().toLowerCase();
  const shown = q ? names.filter((n) => n.toLowerCase().includes(q)) : names;
  el.list.innerHTML = "";
  for (const name of shown) {
    const b = document.createElement("button");
    b.type = "button";
    b.className = "chip";
    b.textContent = name;
    b.addEventListener("click", () => submit(name, b));
    el.list.appendChild(b);
  }
  el.empty.hidden = shown.length > 0;
  el.count.textContent = names.length ? `${shown.length}/${names.length}` : "";
}

function setDone(text, hint) {
  submitted = true;
  el.body.classList.add("done");
  el.title.textContent = text;
  if (hint) el.hint.textContent = hint;
}

async function send(name) {
  try {
    await core.invoke("pick_name", { sessionId, name });
  } catch (e) {
    submitted = false;
    el.body.classList.remove("done");
    el.hint.textContent = "提交失败，请重试";
    console.error(e);
  }
}

function submit(name, node) {
  if (submitted || !name) return;
  node?.classList.add("picked");
  setDone("已记录，谢谢", name);
  send(name);
}

function submitTyped() {
  if (submitted) return;
  const name = el.name.value.trim();
  if (!name) {
    el.typedHint.textContent = "请先写下姓名";
    el.name.focus();
    return;
  }
  const inList = names.some((n) => n === name);
  setDone("已记录，谢谢", name);
  el.typedHint.textContent = inList ? "已在名单中" : "不在名单中，已如实上报";
  send(name);
}

function start(payload) {
  sessionId = payload.sessionId ?? 0;
  names = Array.isArray(payload.names) ? payload.names : [];
  mode = payload.mode === "typed" ? "typed" : "pick";
  submitted = false;
  el.body.classList.remove("done");

  const isTyped = mode === "typed";
  el.pick.hidden = isTyped;
  el.typed.hidden = !isTyped;
  // 手写模式下"名单里没有我"没有意义，隐藏掉避免误点。
  el.cancel.hidden = isTyped;

  el.title.textContent = isTyped ? "请手写你的姓名" : "请选择你的姓名";
  el.hint.textContent = isTyped
    ? "写完后按提交，名字会显示在桌面右下角"
    : "点自己的名字即完成点名";

  el.search.value = "";
  el.name.value = "";
  el.typedHint.textContent = "";

  if (isTyped) {
    el.name.focus();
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
el.name.addEventListener("keydown", (e) => {
  if (e.key === "Enter") submitTyped();
});
el.submit.addEventListener("click", submitTyped);

el.cancel.addEventListener("click", async () => {
  if (submitted) return;
  setDone("已上报：名单中未找到", "老师会看到这条记录");
  try {
    await core.invoke("dismiss_rollcall", { sessionId });
  } catch (e) {
    console.error(e);
  }
});

(async () => {
  try {
    await event?.listen("rollcall-start", (e) => start(e.payload ?? {}));
    await event?.listen("rollcall-stop", () => {
      if (!submitted) setDone("本轮点名已结束", "老师已结束本轮点名");
      el.list.innerHTML = "";
      el.empty.hidden = true;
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
