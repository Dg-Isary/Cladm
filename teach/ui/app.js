// cladm 教师端控制台前端。
//
// 只做三件事：拉数据、发指令、把结果说出来。
// 所有跨进程动作都通过 `core.invoke` 调 Rust 命令；Rust 侧负责落库与下发。

const { core } = window.__TAURI__ ?? {};
const invoke = (cmd, args) => core.invoke(cmd, args ?? {});

const $ = (id) => document.getElementById(id);

let selected = new Set();
let seatsCache = [];
let namesBySeat = new Map();
let loadedConfig = null;
let activeTab = "seats";

// ---------------------------------------------------------------------------
// 通用
// ---------------------------------------------------------------------------

function toast(text, bad = false) {
  const el = document.createElement("div");
  el.className = "toast" + (bad ? " bad" : "");
  el.textContent = text;
  document.body.appendChild(el);
  setTimeout(() => el.remove(), 3600);
}

function fmtTime(ms) {
  if (!ms) return "—";
  const d = new Date(Number(ms));
  const p = (n) => String(n).padStart(2, "0");
  return `${d.getMonth() + 1}-${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}:${p(d.getSeconds())}`;
}

/// 把"多少毫秒前"说成人话。
function fmtAgo(ms) {
  const s = Math.max(0, Math.round((ms ?? 0) / 1000));
  if (s < 60) return `${s} 秒前`;
  if (s < 3600) return `${Math.round(s / 60)} 分钟前`;
  if (s < 86400) return `${Math.round(s / 3600)} 小时前`;
  return `${Math.round(s / 86400)} 天前`;
}

function esc(v) {
  return String(v ?? "").replace(/[&<>"']/g, (c) =>
    ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c],
  );
}

function selSeats() {
  return [...selected];
}

function updateSelInfo() {
  const n = selected.size;
  $("selinfo").textContent = n ? `已选 ${n} 台` : "未选择座位";
}

// ---------------------------------------------------------------------------
// 座位
// ---------------------------------------------------------------------------

/**
 * 健康状态标签：绿=正常 / 红=异常 / 灰=暂无心跳数据。
 *
 * 只用于**真的有好坏之分**的东西（在线、网络）。
 */
function healthChip(label, state) {
  const cls = state === true ? "ok" : state === false ? "bad" : "";
  return `<span class="chip ${cls}">${esc(label)}</span>`;
}

/**
 * 开关状态标签：蓝=开 / 灰=关。
 *
 * 「极域」「拦截」是**功能开关**，不是健康状态 —— 没开不代表出故障。
 * 以前它们也用红/绿，红色会让人以为机器坏了，其实只是这节课没启用。
 */
function toggleChip(label, on) {
  const known = on === true || on === false;
  const cls = !known ? "off" : on ? "on" : "off";
  const text = !known ? `${label} ?` : `${label} ${on ? "开" : "关"}`;
  return `<span class="chip ${cls}">${esc(text)}</span>`;
}

function renderSeats() {
  const grid = $("seat-grid");
  if (!seatsCache.length) {
    grid.innerHTML = `<div class="empty">还没有学生机接入。请确认学生端服务已启动，并指向本机 ${location.hostname ? "" : ""}5101 端口。</div>`;
    return;
  }

  grid.innerHTML = seatsCache
    .map((s) => {
      const id = s.seatId;
      const online = s.online;
      const isSel = selected.has(id);
      const name = namesBySeat.get(id) || "";
      const pend = rollPending.get(id);
      // 学生已选中、等老师确认：座位卡上直接给「确认 / 退回」。
      const pendHtml = pend
        ? `<div class="pending">
             <span>待确认：<b>${esc(pend.name)}</b></span>
             <button type="button" class="primary" data-confirm="${esc(id)}">确认</button>
             <button type="button" class="ghost" data-reject="${esc(id)}">退回</button>
           </div>`
        : "";
      const link = s.link;
      const linkOk = link === "up" ? true : link ? false : null;
      const spool = s.pendingSpool;
      const spoolChip =
        spool > 0 ? `<span class="chip warn">待传 ${spool}</span>` : "";

      // 离线档案：来自数据库，没有心跳数据；给"最后在线"时间与删除按钮。
      const known = !!s.known;
      const lastSeen = known
        ? `<div class="meta">最后在线：${fmtAgo(s.lastSeenMsAgo)}</div>`
        : "";
      const forgetBtn = known
        ? `<button class="forget" data-forget="${esc(id)}" title="把这台离线机器从名单里删掉">删除</button>`
        : "";

      return `<div class="seatcard ${online ? "online" : "offline"} ${known ? "known" : ""} ${isSel ? "sel" : ""}" data-seat="${esc(id)}">
        <div class="id"><span>${esc(id)}</span>${forgetBtn}</div>
        <div class="name">${esc(name)}</div>
        <div class="meta">${esc(s.ip || "—")}${s.hostname && s.hostname !== id ? " · " + esc(s.hostname) : ""}</div>
        ${lastSeen}
        <div class="flags">
          ${healthChip(online ? "在线" : "离线", online)}
          ${healthChip("网络", linkOk)}
          ${toggleChip("极域", s.eclassAlive)}
          ${toggleChip("拦截", s.blockEnabled)}
          ${spoolChip}
        </div>
        ${pendHtml}
      </div>`;
    })
    .join("");

  grid.querySelectorAll(".seatcard").forEach((card) => {
    card.addEventListener("click", (ev) => {
      if (ev.target.closest("[data-forget],[data-confirm],[data-reject]")) return; // 按钮自己处理
      const id = card.dataset.seat;
      if (card.classList.contains("known")) {
        // 离线机器下发了也没人收。
        return toast("这台机器已离线，不能下发指令（可点「删除」移出名单）", true);
      }
      if (selected.has(id)) selected.delete(id);
      else selected.add(id);
      updateSelInfo();
      renderSeats();
    });
  });

  grid.querySelectorAll("[data-forget]").forEach((btn) => {
    btn.addEventListener("click", async (ev) => {
      ev.stopPropagation();
      const id = btn.dataset.forget;
      try {
        await invoke("forget_seat", { seatId: id });
        selected.delete(id);
        toast(`已删除离线机器 ${id}`);
        refreshSeats();
      } catch (e) {
        toast(`删除失败: ${e}`, true);
      }
    });
  });

  grid.querySelectorAll("[data-confirm]").forEach((btn) => {
    btn.addEventListener("click", async (ev) => {
      ev.stopPropagation();
      try {
        const r = await invoke("confirm_roll", { seat: btn.dataset.confirm });
        toast(r.ok ? `已确认：${r.name}` : `「${r.name}」已被选走，已退回该学生`);
        await refreshRollPending();
        refreshSeats();
      } catch (e) {
        toast(`确认失败: ${e}`, true);
      }
    });
  });

  grid.querySelectorAll("[data-reject]").forEach((btn) => {
    btn.addEventListener("click", async (ev) => {
      ev.stopPropagation();
      try {
        await invoke("reject_roll", { seat: btn.dataset.reject, reason: null });
        toast("已退回该学生的选择");
        await refreshRollPending();
        refreshSeats();
      } catch (e) {
        toast(`退回失败: ${e}`, true);
      }
    });
  });
}

/// 学生「选中等确认」的名单：座位 → {name, class}。
let rollPending = new Map();

async function refreshRollPending() {
  try {
    const r = await invoke("roll_pending");
    rollPending = new Map((r.pending || []).map((p) => [p.seat, p]));
  } catch (e) {
    console.error("读取待确认点名失败", e);
  }
}

async function refreshSeats() {
  try {
    seatsCache = await invoke("seats");
    fillSeatSelects();
    fillTimerSeatOptions();
    renderSeats();
    updateSelInfo();
  } catch (e) {
    console.error(e);
  }
}

/// 座位筛选下拉：把当前全部座位（在线 + 离线档案）填进 #ev-seat / #br-seat。
function fillSeatSelects() {
  const ids = seatsCache.map((s) => s.seatId).filter(Boolean);
  for (const id of ["ev-seat", "br-seat"]) {
    const sel = $(id);
    if (!sel) continue;
    const cur = sel.value;
    sel.innerHTML =
      `<option value="">全部座位</option>` +
      ids.map((s) => `<option value="${esc(s)}">${esc(s)}</option>`).join("");
    if (cur && ids.includes(cur)) sel.value = cur;
  }
}

async function refreshStats() {
  try {
    const s = await invoke("stats");
    $("m-online").textContent = s.online ?? 0;
    $("m-seats").textContent = s.seats ?? 0;
    $("m-alerts").textContent = s.alerts24h ?? 0;
    $("m-browse").textContent = s.browse ?? 0;

    const parts = [];
    if (s.agentPort) parts.push(`<span class="ok">学生端 :${s.agentPort}</span>`);
    else parts.push(`<span class="bad">学生端端口未绑定</span>`);
    $("ports").innerHTML = parts.join("");
  } catch (e) {
    console.error(e);
  }
}

/// 座位 → 姓名：直接问教师端数据库里当前场次的占用表（比从事件摘要里猜可靠，
/// 手动清除姓名后也会立刻反映）。
async function refreshNames() {
  try {
    const map = await invoke("seat_names");
    namesBySeat = new Map(Object.entries(map || {}));
  } catch (e) {
    console.error(e);
  }
}

/// 座位页的快捷开关：游戏拦截一开一关。
///
/// 只改 `block.enabled` 一个字段，其余策略原样保留 —— 用完整配置回写，
/// 避免把老师别处的设置冲掉。
let blockOn = null;

async function refreshBlockChip() {
  try {
    const c = await invoke("get_config");
    blockOn = !!c.block?.enabled;
    const b = $("btn-block");
    if (!b) return;
    b.textContent = `拦截：${blockOn ? "开" : "关"}`;
    b.className = blockOn ? "primary" : "ghost";
    const n = (c.block?.exes ?? []).length;
    b.title = blockOn
      ? `游戏拦截已开启（名单 ${n} 个）——点击关闭`
      : `游戏拦截已关闭（名单 ${n} 个）——点击开启`;
  } catch (e) {
    console.warn("读取拦截状态失败", e);
  }
}

async function toggleBlock() {
  try {
    const c = await invoke("get_config");
    const next = !c.block?.enabled;
    if (next && (c.block?.exes ?? []).length === 0) {
      return toast("拦截名单是空的，先到「策略」页填要拦的程序", true);
    }
    c.block.enabled = next;
    await invoke("apply_config", { config: c });
    toast(`游戏拦截已${next ? "开启" : "关闭"}`);
    refreshBlockChip();
  } catch (e) {
    toast(`切换拦截失败: ${e}`, true);
  }
}

// ---------------------------------------------------------------------------
// 事件 / 浏览
// ---------------------------------------------------------------------------

const EV_LEVEL_TEXT = { high: "告警", medium: "异常", low: "常规" };

async function refreshEvents() {
  try {
    // 先把"库里有多少、窗口内有多少"写出来：
    // 以后遇到"没数据"能立刻分清是没收到、还是被过滤掉了。
    try {
      const d = await invoke("db_diag", { hours: Number($("ev-hours").value) });
      const el = $("db-info");
      if (el) {
        el.textContent =
          `数据目录 ${d.dataDir} · 库里共 ${d.eventsTotal} 条` +
          `（时间范围 ${d.eventsMinTs ? fmtTime(d.eventsMinTs) : "—"} ~ ${d.eventsMaxTs ? fmtTime(d.eventsMaxTs) : "—"}）` +
          ` · 当前筛选窗口内 ${d.eventsInWindow} 条`;
      }
    } catch (e) {
      console.warn("读取数据库诊断失败", e);
    }
    const rows = await invoke("events", {
      seat: $("ev-seat").value.trim() || null,
      category: $("ev-cat").value || null,
      level: $("ev-level")?.value || null,
      hours: Number($("ev-hours").value),
      limit: 500,
    });
    const tbody = $("ev-table").querySelector("tbody");
    tbody.innerHTML = rows
      .map(
        (r) => `<tr class="${r.alert ? "alert" : ""}">
          <td class="mono">${fmtTime(r.ts)}</td>
          <td>${esc(r.seat)}</td>
          <td>${esc(r.category)}</td>
          <td><span class="ev-lv ev-lv-${esc(r.level || "low")}">${esc(EV_LEVEL_TEXT[r.level] || r.level || "—")}</span></td>
          <td>${esc(r.summary)}</td>
        </tr>`,
      )
      .join("") || `<tr><td colspan="5" class="empty">没有匹配的事件</td></tr>`;
  } catch (e) {
    toast(`读取事件失败: ${e}`, true);
  }
}

// ---------------------------------------------------------------------------
// 浏览记录「IDF 排行」（右侧栏）——排序 / 多选域名筛选 / 滚轮下拉查看全部
// ---------------------------------------------------------------------------
//
// 后端 `top_browse_idf`：DF 按 seat 去重后的平滑 IDF，域名 + URL 形态两种粒度。
//   * 不设 Top N：limit 传 null → 后端不截断；这里按 80 条一批渲染，滚到底再加载下一批。
//   * 排序按钮：IDF 综合分 / 访问次数 / 设备数 / 域名；再点同一个按钮切升/降序。
//   * 勾选域名（可多选，OR 匹配）：排行列表与下方浏览明细一起过滤；
//     点已选域名 tag 的 ×、取消勾选、或「清空筛选」取消；清空后恢复全量列表。

const RANK_CHUNK = 80;
const RANK_DEFAULT_DIR = { score: -1, visits: -1, seats: -1, host: 1 };
// 浏览 IDF 百分比降权系数（与后端 browse_rank::DOWNWEIGHT_FACTOR 一致）：
// 每点一次 score = base_score × 0.8^clicks。放在这里保证 rankRowHtml 之前已初始化。
const BROWSE_DOWNWEIGHT_FACTOR = 0.8;
const rankState = {
  items: [], // 后端返回的全部 BrowseIdfItem
  sortKey: "score",
  sortDir: -1, // -1 降序 / 1 升序
  selected: new Set(), // 已勾选的域名（多选）
  showAll: false, // 筛选生效时临时「显示全部域名」方便继续勾选
  rows: [], // 当前排序/过滤后的行
  rendered: 0,
};

function rankEffectiveHosts() {
  // 已勾选域名优先；没勾选时兼容工具栏里的单域名输入
  const arr = [...rankState.selected];
  if (!arr.length) {
    const typed = ($("br-host")?.value || "").trim();
    if (typed) arr.push(typed);
  }
  return arr;
}

// 排行通用排序（浏览 IDF 与 AdGuard DNS 审计共用）：
//   * 已勾选的域名永远置顶（两组内部再按当前排序字段）；
//   * key 为 host 时按中文域名排序，其余按数值；再按 score/host/url_shape 做确定性 tie-break。
function rankSortRows(rows, key, dir, selected) {
  rows.sort((a, b) => {
    const sa = selected.has(a.host) ? 0 : 1;
    const sb = selected.has(b.host) ? 0 : 1;
    if (sa !== sb) return sa - sb; // 已勾选的置顶（两组内部再按当前排序）
    let d = 0;
    if (key === "host") d = String(a.host || "").localeCompare(String(b.host || ""), "zh-CN");
    else d = (Number(a[key]) || 0) - (Number(b[key]) || 0);
    if (d === 0) d = (Number(b.score) || 0) - (Number(a.score) || 0);
    if (d === 0) d = String(a.host || "").localeCompare(String(b.host || ""));
    if (d === 0) d = String(a.url_shape || "").localeCompare(String(b.url_shape || ""));
    return d * dir;
  });
  return rows;
}

function rankVisibleRows() {
  // 勾选域名不再隐藏其它域名（否则勾一个就没法接着勾别的）：
  // 全部行都保留，已勾选的「上浮置顶」；域名勾选只用来过滤下方明细表。
  return rankSortRows(rankState.items.slice(), rankState.sortKey, rankState.sortDir, rankState.selected);
}

function rankShapePath(it) {
  const shape = String(it.url_shape || "");
  const host = String(it.host || "");
  return shape.startsWith(host) ? shape.slice(host.length) || "/" : shape;
}

function rankRowHtml(it) {
  const host = String(it.host || "");
  const checked = rankState.selected.has(host) ? " checked" : "";
  const sel = rankState.selected.has(host) ? " sel" : "";
  const reasons = (it.reasons || [])
    .map((r) => `<span class="rk-tag" title="命中原因：${esc(r)}">${esc(r)}</span>`)
    .join("");
  const title = it.sample_title
    ? `<span class="rk-title" title="${esc(it.sample_title)}">${esc(it.sample_title)}</span>`
    : "";
  return `<div class="rk-row${sel}" data-host="${esc(host)}">
    <label class="rk-check" title="勾选这个域名筛选（可多选）"><input type="checkbox" class="rk-ck" data-host="${esc(host)}"${checked} /></label>
    <div class="rk-main">
      <div class="rk-line1"><span class="rk-host" title="${esc(host)}">${esc(host)}</span><span class="rk-score" title="IDF 综合分（越高越值得看；每次降权 ×0.8）">${Number(it.score || 0).toFixed(2)}</span>
        <button type="button" class="ghost mini rk-down" data-down="${esc(it.url_shape || "")}" title="降权：每点一次综合分 ×0.8（百分比降权，只影响本机排行；可多次点，越点越低）">降权 ×0.8</button>
        ${
          Number(it.downweight) > 0
            ? `<span class="rk-dn" title="已降权 ${Number(it.downweight)} 次：综合分 ×0.8 的 ${Number(it.downweight)} 次方">已降 ${Number(it.downweight)} 次（×${Math.pow(BROWSE_DOWNWEIGHT_FACTOR, Number(it.downweight)).toFixed(2)}）</span>`
            : ""
        }
      </div>
      <div class="rk-shape" title="${esc(it.url_shape)}">${esc(rankShapePath(it))}</div>
      <div class="rk-meta"><span>访 ${Number(it.visits) || 0}</span><span>${Number(it.seats) || 0} 台</span><span>域名IDF ${Number(it.host_idf || 0).toFixed(2)}</span><span>形态IDF ${Number(it.shape_idf || 0).toFixed(2)}</span>${reasons}${title}</div>
    </div>
  </div>`;
}

function renderRankSort() {
  document.querySelectorAll("#rank-sorts button[data-sort]").forEach((b) => {
    const on = b.dataset.sort === rankState.sortKey;
    b.classList.toggle("on", on);
    const arrow = b.querySelector("i");
    if (arrow) arrow.textContent = on ? (rankState.sortDir === -1 ? "↓" : "↑") : "";
    b.title = on
      ? rankState.sortDir === -1
        ? "当前降序，点击切升序"
        : "当前升序，点击切降序"
      : "点击按这一项排序";
  });
}

function renderRankFilter() {
  const sel = [...rankState.selected];
  const tags = $("rank-tags");
  if (tags) {
    tags.innerHTML = sel.length
      ? sel
          .map(
            (h) =>
              `<span class="rk-chip" data-host="${esc(h)}">${esc(h)}<button type="button" class="rk-x" data-remove="${esc(h)}" aria-label="取消 ${esc(h)}" title="取消这个域名筛选">×</button></span>`,
          )
          .join("")
      : `<span class="rk-none">（未选，显示全部域名）</span>`;
  }
  const clear = $("rank-clear");
  if (clear) clear.hidden = sel.length === 0;
  const showAll = $("rank-showall");
  if (showAll) {
    // 现在始终显示全部域名（勾选项置顶），不再需要「显示全部域名」切换。
    showAll.hidden = true;
  }
}

// 每次往列表追加一批（RANK_CHUNK 行）；滚到底再追加下一批，行再多也不卡。
function pumpRankRows() {
  const list = $("rank-list");
  if (!list || rankState.rendered >= rankState.rows.length) return;
  const end = Math.min(rankState.rows.length, rankState.rendered + RANK_CHUNK);
  let html = "";
  for (let i = rankState.rendered; i < end; i++) html += rankRowHtml(rankState.rows[i]);
  list.insertAdjacentHTML("beforeend", html);
  rankState.rendered = end;
  const more = $("rk-more");
  if (more) {
    more.textContent =
      rankState.rendered < rankState.rows.length
        ? `已显示 ${rankState.rendered} / ${rankState.rows.length} 条 · 向下滚动加载更多`
        : rankState.rows.length > RANK_CHUNK
          ? `已全部显示（${rankState.rows.length} 条）`
          : "";
  }
}

function renderRank() {
  const list = $("rank-list");
  if (!list) return;
  rankState.rows = rankVisibleRows();
  rankState.rendered = 0;
  list.scrollTop = 0;
  list.innerHTML = "";
  renderRankSort();
  renderRankFilter();
  const count = $("rank-count");
  if (count) {
    count.textContent = rankState.rows.length
      ? rankState.selected.size
        ? `已选 ${rankState.selected.size} 个域名（置顶）· 共 ${rankState.rows.length} 条，明细只看已选`
        : `共 ${rankState.rows.length} 条`
      : "";
  }
  if (!rankState.rows.length) {
    list.innerHTML = `<div class="empty">暂无数据</div>`;
    const more = $("rk-more");
    if (more) more.textContent = "";
    return;
  }
  pumpRankRows();
}

async function refreshBrowseDetail() {
  try {
    const hours = Number($("br-hours").value);
    const hosts = rankEffectiveHosts();
    const args = {
      seat: $("br-seat").value.trim() || null,
      keyword: $("br-kw").value.trim() || null,
      hours,
      limit: 500,
    };
    if (hosts.length) {
      // 联动筛选：多选域名走 hosts 数组（OR 匹配；后端仍兼容旧的单 host 参数）
      args.hosts = hosts;
    } else {
      args.host = null;
    }
    const rows = await invoke("browse_log", args);
    const tbody = $("br-table").querySelector("tbody");
    tbody.innerHTML =
      rows
        .map(
          (r) => `<tr>
          <td class="mono">${fmtTime(r.ts)}</td>
          <td>${esc(r.seat)}</td>
          <td class="mono">${esc(r.host)}</td>
          <td class="url" title="${esc(r.url)}">${esc(r.title || r.url)}</td>
          <td><button class="ghost mini" data-open="${esc(r.url)}">打开</button></td>
        </tr>`,
        )
        .join("") || `<tr><td colspan="5" class="empty">没有匹配的浏览记录</td></tr>`;
  } catch (e) {
    toast(`读取浏览记录失败: ${e}`, true);
  }
}

async function refreshBrowse() {
  try {
    const hours = Number($("br-hours").value);
    // limit: null → 后端不截断（去掉旧 top_hosts 的 Top-N 截断）
    const items = await invoke("top_browse_idf", { hours, limit: null });
    rankState.items = Array.isArray(items) ? items : [];
    // 窗口切换后已选域名可能已不在数据里，顺手清掉
    const hostsNow = new Set(rankState.items.map((it) => it.host));
    for (const h of [...rankState.selected]) if (!hostsNow.has(h)) rankState.selected.delete(h);
    renderRank();
  } catch (e) {
    rankState.items = [];
    renderRank();
    toast(`读取 IDF 排行失败: ${e}`, true);
  }
  await refreshBrowseDetail();
}
// ---------------------------------------------------------------------------
// 弹窗
// ---------------------------------------------------------------------------

function openDialog(html) {
  $("dialog").innerHTML = html;
  $("modal").hidden = false;
}

function closeDialog() {
  $("modal").hidden = true;
  $("dialog").innerHTML = "";
}

$("modal").addEventListener("click", (e) => {
  if (e.target === $("modal")) closeDialog();
});

function dialogFoot(confirmId, confirmText, danger = false) {
  return `<div class="foot">
    <button class="ghost" id="dlg-cancel">取消</button>
    <button class="${danger ? "warn" : "primary"}" id="${confirmId}">${confirmText}</button>
  </div>`;
}

function bindCancel() {
  $("dlg-cancel")?.addEventListener("click", closeDialog);
}

// ---- 发消息 ----
function openMessage() {
  openDialog(`
    <h2>向选中的座位发消息</h2>
    <p class="note">学生端会以横幅形式显示；未选择座位则发给全部在线机器。</p>
    <textarea id="msg-text" rows="4" placeholder="例如：还有 5 分钟下课，请保存作业"></textarea>
    <div class="row">显示时长（秒） <input id="msg-secs" type="number" min="3" max="120" value="30" /></div>
    ${dialogFoot("dlg-ok", "发送")}
  `);
  bindCancel();
  $("msg-text").focus();
  $("dlg-ok").addEventListener("click", async () => {
    const text = $("msg-text").value.trim();
    if (!text) return toast("消息不能为空", true);
    const secs = Number($("msg-secs").value) || 30;
    try {
      const n = await invoke("send_command", {
        seats: selSeats(),
        command: { type: "message", text, timeout_secs: secs },
      });
      toast(`已发送到 ${n} 台`);
      closeDialog();
    } catch (e) {
      toast(`发送失败: ${e}`, true);
    }
  });
}

// ---- 重启 ----
function openRestart() {
  openDialog(`
    <h2>重启选中的座位</h2>
    <p class="note">这是"立即重启"，会打断学生操作。下课时请用「下课关机」的冒泡方式。</p>
    <div class="row">延迟（秒） <input id="rs-delay" type="number" min="0" max="300" value="10" /></div>
    ${dialogFoot("dlg-ok", "重启", true)}
  `);
  bindCancel();
  $("dlg-ok").addEventListener("click", async () => {
    const delay = Number($("rs-delay").value) || 0;
    try {
      const n = await invoke("send_command", {
        seats: selSeats(),
        command: { type: "restart", delay_secs: delay },
      });
      toast(`已通知 ${n} 台重启`);
      closeDialog();
    } catch (e) {
      toast(`失败: ${e}`, true);
    }
  });
}

// ---- 点名 ----

/**
 * CSV 导入：把文件里的第一列填进名单框。
 *
 * 零依赖：解析全在浏览器里做，不引入任何 Rust crate。
 * 编码上先按 UTF-8 严格解，失败就按 GBK —— Excel 在中文 Windows 上
 * 导出的 CSV 默认是 GBK，不处理会全是乱码。
 */
function parseRosterCsv(text) {
  const out = [];
  for (const rawLine of text.split(/\r?\n/)) {
    const line = rawLine.replace(/^\u{feff}/, "").trim();
    if (!line) continue;
    // 只取第一列；支持双引号包裹（Excel 遇到逗号会自动加引号）。
    let cell = "";
    if (line.startsWith('"')) {
      const end = line.indexOf('"', 1);
      cell = end > 0 ? line.slice(1, end) : line.slice(1);
    } else {
      cell = line.split(",")[0];
    }
    cell = cell.trim();
    if (!cell) continue;
    out.push(cell);
  }
  // 第一行是表头就丢掉（"姓名"/"name"/"学生" 之类）。
  if (out.length > 0 && /^(姓名|名字|学生|name|student)$/i.test(out[0])) {
    out.shift();
  }
  // 去重，保留首次出现的顺序。
  return [...new Set(out)];
}

function decodeRosterBuffer(buf) {
  const bytes = new Uint8Array(buf);
  try {
    return new TextDecoder("utf-8", { fatal: true }).decode(bytes);
  } catch {
    try {
      return new TextDecoder("gbk").decode(bytes);
    } catch {
      return new TextDecoder("utf-8").decode(bytes);
    }
  }
}

function bindRosterImport() {
  const btn = $("rc-import");
  const file = $("rc-file");
  const note = $("rc-import-note");
  const area = $("rc-names");
  if (!btn || !file || !area) return;

  btn.addEventListener("click", () => file.click());
  file.addEventListener("change", async () => {
    const f = file.files && file.files[0];
    if (!f) return;
    try {
      const text = decodeRosterBuffer(await f.arrayBuffer());
      const names = parseRosterCsv(text);
      if (names.length === 0) {
        return toast("这个文件里没读到名字（只认第一列）", true);
      }
      // 追加而不是覆盖：老师可能已经手填了一部分。
      const existing = area.value
        .split(/\r?\n/)
        .map((s) => s.trim())
        .filter(Boolean);
      const merged = [...new Set([...existing, ...names])];
      area.value = merged.join("\n");
      if (note) note.textContent = `已导入 ${names.length} 个名字，名单共 ${merged.length} 个`;
      toast(`已导入 ${names.length} 个名字`);
    } catch (e) {
      toast(`导入失败: ${e}`, true);
    } finally {
      file.value = ""; // 允许重复导入同一个文件
    }
  });
}

// ---- 班级名册 ----
//
// 老师不该每次手打一列名字：这里可以把名单存成班级，下次直接选。
// 数据在数据目录的 classes.json，换机器拷一个文件就走。
async function refreshClassOptions(keep) {
  const sel = $("rc-class");
  if (!sel) return;
  try {
    const list = await invoke("classes_list");
    const cur = keep ?? sel.value;
    sel.innerHTML =
      `<option value="">（不选班级，直接用下面的名单）</option>` +
      list
        .map(
          (c) =>
            `<option value="${esc(c.name)}">${esc(c.name)}（${c.count} 人）</option>`,
        )
        .join("");
    sel.value = list.some((c) => c.name === cur) ? cur : "";
  } catch (e) {
    console.warn("读取班级失败", e);
  }
}

function bindClassPicker() {
  refreshClassOptions("");
  // 选班级 -> 把名单填进文本框（手写模式不需要名单，但留着也没坏处）
  $("rc-class").addEventListener("change", async () => {
    const name = $("rc-class").value;
    if (!name) return;
    try {
      const names = await invoke("class_names", { name });
      $("rc-names").value = names.join("\n");
      $("rc-import-note").textContent = `已载入「${name}」${names.length} 人`;
    } catch (e) {
      toast(`载入班级失败: ${e}`, true);
    }
  });

  // 把当前名单存成班级
  $("rc-class-save").addEventListener("click", async () => {
    const names = $("rc-names")
      .value.split(/\r?\n/)
      .map((s) => s.trim())
      .filter(Boolean);
    if (!names.length) return toast("先填名单再存为班级", true);
    const name = prompt("班级名（同名会覆盖）：", $("rc-class").value || "");
    if (name === null) return;
    try {
      const n = await invoke("class_save", { name, names });
      await refreshClassOptions(name.trim());
      toast(`已保存班级「${name.trim()}」${n} 人`);
      $("rc-import-note").textContent = `已保存为「${name.trim()}」`;
    } catch (e) {
      toast(`保存班级失败: ${e}`, true);
    }
  });

  // 删除选中的班级
  $("rc-class-del").addEventListener("click", async () => {
    const name = $("rc-class").value;
    if (!name) return toast("先在上面选一个班级", true);
    if (!confirm(`删除班级「${name}」？`)) return;
    try {
      await invoke("class_delete", { name });
      await refreshClassOptions("");
      toast(`已删除班级「${name}」`);
    } catch (e) {
      toast(`删除失败: ${e}`, true);
    }
  });
}

function openRollcall() {
  const pickedSeats = selSeats();
  const targetNote = pickedSeats.length
    ? `已选 <b>${pickedSeats.length}</b> 个座位 —— 本次只对选中的座位点名（${esc(pickedSeats.join("、"))}）。`
    : `未选择座位 —— 本次对<b>全部在线座位</b>点名。要只对特定的人点名，先在座位页选中座位，再点「点名」。`;
  openDialog(`
    <h2>点名</h2>
    <p class="note">两种形态：<b>从名单选择</b>——弹窗列出名单让学生点自己的名字；
    <b>手写姓名</b>——弹窗给输入框，学生自己写。手写时不在名单里也可以提交，
    教师端会标记为「不在名单」。</p>
    <p class="note" id="rc-target">${targetNote}</p>
    <div class="row">形态
      <select id="rc-mode">
        <option value="pick">从名单选择</option>
        <option value="typed">学生手写姓名</option>
      </select>
    </div>
    <div class="row">班级
      <select id="rc-class"><option value="">（不选班级，直接用下面的名单）</option></select>
      <button id="rc-class-save" type="button" class="ghost">存为班级</button>
      <button id="rc-class-del" type="button" class="ghost">删除班级</button>
    </div>
    <p class="note" id="rc-hint">名单（每行一个名字，仅「从名单选择」需要）</p>
    <textarea id="rc-names" rows="7" spellcheck="false" placeholder="张三&#10;李四&#10;王五"></textarea>
    <div class="row">
      <button id="rc-import" type="button">导入 CSV</button>
      <input id="rc-file" type="file" accept=".csv,.txt,text/csv" hidden />
      <span class="note" id="rc-import-note">也可以直接从 Excel 复制一列粘贴进来</span>
    </div>
    ${dialogFoot("dlg-ok", "发起点名")}
  `);
  bindCancel();
  bindRosterImport();
  bindClassPicker();
  $("dlg-ok").addEventListener("click", async () => {
    const mode = $("rc-mode").value;
    const names = $("rc-names")
      .value.split(/\r?\n/)
      .map((s) => s.trim())
      .filter(Boolean);
    if (mode === "pick" && names.length === 0) {
      return toast("「从名单选择」需要先填名单", true);
    }
    try {
      const r = await invoke("start_rollcall", {
        names,
        mode,
        className: $("rc-class").value || null,
        seats: pickedSeats.length ? pickedSeats : null,
      });
      window.__rcSession = r.session;
      if (r.sent === 0) {
        // 最常见的就是这个：一台在线的学生机都没有。
        toast("已发起，但没有在线学生机收到 —— 请先确认学生端在线", true);
      } else {
        toast(`点名场次 ${r.session} 已下发到 ${r.sent} 台`);
      }
      closeDialog();
      refreshSeats();
    } catch (e) {
      toast(`发起失败: ${e}`, true);
    }
  });
}

// ---- 下课（冒泡） ----
// 对话框里填的参数会保存到教师端配置文件（teacher-settings.json）：
// 下次打开按「下课关机 / 下课重启」各自记住的值填回去；定时任务也用这份参数。
async function openDismiss(presetMode) {
  const total = selected.size || seatsCache.filter((s) => s.online).length;
  const mode = presetMode === "restart" ? "restart" : "shutdown";
  let saved = null;
  try {
    saved = await invoke("get_settings");
  } catch (e) {
    console.warn("读取下课默认参数失败", e);
  }
  const d = (saved && saved.dismiss && saved.dismiss[mode]) || {
    windowSecs: 60,
    batches: 6,
    countdownSecs: 10,
    reason: "下课",
  };
  const startAct = mode === "restart" ? "重启" : "关机";
  openDialog(`
    <h2>下课：冒泡式${startAct}</h2>
    <p class="note">把 ${total} 台机器<b>分成若干批</b>撒在设定的时间内：
    同一批同时弹全屏提示，批次之间随机错开。执行者是系统服务，
    学生结束界面也拦不住关机/重启。参数保存在配置文件里，下次自动带出。</p>
    <div class="row">动作
      <select id="dm-mode">
        <option value="shutdown">关机</option>
        <option value="restart">重启</option>
      </select>
    </div>
    <div class="row">总时长（秒） <input id="dm-window" type="number" min="10" max="600" value="${Number(d.windowSecs) || 60}" /></div>
    <div class="row">分几批 <input id="dm-batches" type="number" min="1" max="${Math.max(1, total)}" value="${Math.max(1, Number(d.batches) || 6)}" /></div>
    <div class="row">单台倒计时（秒） <input id="dm-countdown" type="number" min="3" max="120" value="${Number(d.countdownSecs) || 10}" /></div>
    <div class="row">提示文字 <input id="dm-reason" placeholder="下课" value="${esc(d.reason || "下课")}" /></div>
    <p class="note" id="dm-preview"></p>
    ${dialogFoot("dlg-ok", "开始下课", true)}
  `);
  bindCancel();
  $("dm-mode").value = mode;

  const preview = () => {
    const win = Number($("dm-window").value) || 60;
    const nb = Math.max(1, Number($("dm-batches").value) || 6);
    const cd = Number($("dm-countdown").value) || 10;
    const per = Math.ceil(total / nb);
    const word = $("dm-mode").value === "restart" ? "重启" : "关机";
    $("dm-preview").innerHTML =
      `约 <b>${per} 台同时</b>，共 ${nb} 批，平均每 <b>${(win / nb).toFixed(1)} 秒</b>一批；
       第一台 ${cd} 秒后${word}，最后一台约 ${win + cd} 秒后${word}。`;
  };
  ["dm-window", "dm-batches", "dm-countdown"].forEach((id) =>
    $(id).addEventListener("input", preview),
  );
  $("dm-mode").addEventListener("change", preview);
  preview();

  $("dlg-ok").addEventListener("click", async () => {
    try {
      const info = await invoke("start_dismissal", {
        mode: $("dm-mode").value,
        windowSecs: Number($("dm-window").value) || 60,
        batches: Number($("dm-batches").value) || 6,
        countdownSecs: Number($("dm-countdown").value) || 10,
        reason: $("dm-reason").value.trim() || null,
        seats: selected.size ? selSeats() : null,
      });
      window.__dmSession = info.sessionId;
      toast(
        `下课已排队：${info.queued}/${info.total} 台，${info.batches} 批，约 ${info.lastAtSecs} 秒完成`,
      );
      closeDialog();
      offerCancel(info.sessionId, info.lastAtSecs);
    } catch (e) {
      toast(`下课失败: ${e}`, true);
    }
  });
}
/// 给一个"撤销"入口：点错了要能停。
function offerCancel(sessionId, lastSecs) {
  const el = document.createElement("div");
  el.className = "toast";
  el.innerHTML = `下课场次 ${sessionId} 已排队（约 ${lastSecs} 秒）&nbsp;
    <button class="ghost" id="dm-cancel">撤销</button>`;
  document.body.appendChild(el);
  el.querySelector("#dm-cancel").addEventListener("click", async () => {
    try {
      const n = await invoke("cancel_dismissal", { sessionId });
      toast(`已撤销（通知 ${n} 台）`);
    } catch (e) {
      toast(`撤销失败: ${e}`, true);
    }
    el.remove();
  });
  setTimeout(() => el.remove(), Math.min(120_000, lastSecs * 1000 + 5_000));
}

// ---------------------------------------------------------------------------
// 策略
// ---------------------------------------------------------------------------

async function loadConfig() {
  try {
    loadedConfig = await invoke("get_config");
    const c = loadedConfig;
    $("cfg-block-enabled").checked = !!c.block?.enabled;
    $("cfg-block-registry").checked = !!c.block?.use_registry;
$("cfg-block-kill").checked = !!c.block?.kill_running;
$("cfg-block-install").checked = !!c.block?.block_install;
$("cfg-block-exes").value = (c.block?.exes ?? []).join("\n");

    $("cfg-ec-enabled").checked = !!c.eclass?.enabled;
    $("cfg-ec-restart").checked = !!c.eclass?.auto_restart;
    $("cfg-ec-proc").value = c.eclass?.process_name ?? "";
    $("cfg-ec-paths").value = (c.eclass?.exe_paths ?? []).join("\n");
    $("cfg-ec-killers").value = (c.eclass?.killer_exes ?? []).join("\n");

    $("cfg-net-action").value = c.net?.action ?? "restart";
    $("cfg-net-after").value = Math.round((c.net?.restart_after_ms ?? 45000) / 1000);
    $("cfg-key-stuck").value = c.key?.stuck_ms ?? 3000;
    $("cfg-ext-enabled").checked = !!c.ext_penalty?.enabled;
    $("cfg-ext-action").value = c.ext_penalty?.action ?? "restart_pc";
    $("cfg-ext-warn").value = c.ext_penalty?.warn_secs ?? 10;

    $("cfg-ov-hint").value = c.overlay?.hint ?? "";
    $("cfg-ov-hint-enabled").checked = c.overlay?.hint_enabled !== false;
    $("cfg-netcfg-enabled").checked = !!c.netcfg?.enabled;
    $("cfg-netcfg-cidr").value = c.netcfg?.cidr ?? "";
    $("cfg-netcfg-action").value = c.netcfg?.action ?? "restart_pc";
    $("cfg-netcfg-warn").value = c.netcfg?.warn_secs ?? 10;
    $("cfg-name-ttl").value = c.name_ttl_hours ?? 12;
    $("cfg-ov-x").value = c.overlay?.offset_x ?? 12;
    $("cfg-ov-y").value = c.overlay?.offset_y ?? 8;
    $("cfg-app-tb-mode").value = c.appearance?.taskbar?.mode ?? "light";
    $("cfg-app-tb-color").value = c.appearance?.taskbar?.color ?? "#ffffff";
    $("cfg-app-ds-mode").value = c.appearance?.desktop?.mode ?? "dark";
    $("cfg-app-ds-color").value = c.appearance?.desktop?.color ?? "#0f172a";
    $("cfg-app-hint-family").value = c.appearance?.hint?.family ?? "";
    $("cfg-app-hint-size").value = c.appearance?.hint?.size ?? 20;
    $("cfg-app-tb-hint-size").value = c.appearance?.hint?.taskbar_size ?? 14;

    $("cfg-teacher").value = c.teacher_addr ?? "";
    $("cfg-rev").textContent = `当前策略 r${c.rev ?? 0}`;
  } catch (e) {
    toast(`读取策略失败: ${e}`, true);
  }
}

async function saveConfig() {
  if (!loadedConfig) return;
  // 在已有配置上就地改，避免把没显示在界面上的字段（spool_dir 等）丢掉。
  const c = JSON.parse(JSON.stringify(loadedConfig));
  const lines = (id) =>
    $(id)
      .value.split(/\r?\n/)
      .map((s) => s.trim())
      .filter(Boolean);

  c.block.enabled = $("cfg-block-enabled").checked;
  c.block.use_registry = $("cfg-block-registry").checked;
c.block.kill_running = $("cfg-block-kill").checked;
c.block.block_install = $("cfg-block-install").checked;
c.block.exes = lines("cfg-block-exes");

  c.eclass.enabled = $("cfg-ec-enabled").checked;
  c.eclass.auto_restart = $("cfg-ec-restart").checked;
  c.eclass.process_name = $("cfg-ec-proc").value.trim();
  c.eclass.exe_paths = lines("cfg-ec-paths");
  c.eclass.killer_exes = lines("cfg-ec-killers");

  c.net.action = $("cfg-net-action").value;
  c.net.restart_after_ms = Math.max(20, Number($("cfg-net-after").value) || 45) * 1000;
  c.key.stuck_ms = Math.max(500, Number($("cfg-key-stuck").value) || 3000);
  c.ext_penalty = {
    enabled: !!$("cfg-ext-enabled").checked,
    action: $("cfg-ext-action").value || "restart_pc",
    warn_secs: Math.min(300, Math.max(1, Number($("cfg-ext-warn").value) || 10)),
  };

  c.overlay.hint = $("cfg-ov-hint").value.trim();
  c.overlay.hint_enabled = !!$("cfg-ov-hint-enabled").checked;
  c.netcfg = {
    enabled: !!$("cfg-netcfg-enabled").checked,
    cidr: $("cfg-netcfg-cidr").value.trim(),
    action: $("cfg-netcfg-action").value === "warn_only" ? "warn_only" : "restart_pc",
    warn_secs: Math.min(300, Math.max(1, Number($("cfg-netcfg-warn").value) || 10)),
  };
  c.name_ttl_hours = Math.max(0, Number($("cfg-name-ttl").value) || 0);
  c.overlay.offset_x = Number($("cfg-ov-x").value) || 0;
  c.overlay.offset_y = Number($("cfg-ov-y").value) || 0;
  c.appearance = {
    taskbar: { mode: $("cfg-app-tb-mode").value, color: $("cfg-app-tb-color").value },
    desktop: { mode: $("cfg-app-ds-mode").value, color: $("cfg-app-ds-color").value },
    hint: {
      size: Math.min(72, Math.max(10, Number($("cfg-app-hint-size").value) || 20)),
      taskbar_size: Math.min(72, Math.max(10, Number($("cfg-app-tb-hint-size").value) || 14)),
      color: loadedConfig.appearance?.hint?.color || "#ffd700",
      family: $("cfg-app-hint-family").value.trim(),
    },
  };

  c.teacher_addr = $("cfg-teacher").value.trim() || null;

  // 启用拦截但名单为空 → 明确拦下来，避免"开了却没拦任何东西"的误会。
  if (c.block.enabled && c.block.exes.length === 0) {
    return toast("启用了游戏拦截但名单为空，请先填写或取消勾选", true);
  }
  if (c.eclass.enabled && !c.eclass.process_name) {
    return toast("启用了极域守护但进程名为空", true);
  }
  if (c.netcfg.enabled && !/^\d{1,3}(\.\d{1,3}){3}\/\d{1,2}$/.test(c.netcfg.cidr)) {
    return toast("启用了网络配置校验，请填写有效的 IPv4 CIDR（如 192.168.1.0/24）", true);
  }

  try {
    const rev = await invoke("apply_config", { config: c });
    loadedConfig = c;
    loadedConfig.rev = rev;
    $("cfg-rev").textContent = `当前策略 r${rev}`;
    toast(`策略 r${rev} 已下发`);
  } catch (e) {
    toast(`下发失败: ${e}`, true);
  }
}

$("cfg-netcfg-auto")?.addEventListener("click", async () => {
  try {
    const r = await invoke("auto_netcfg_cidr");
    if (!r?.cidr) return toast("没有拿到可用的学生 IP", true);
    $("cfg-netcfg-cidr").value = r.cidr;
    toast(`已按在线座位 ${r.seatId || "?"} 的 IP ${r.ip} 填入 ${r.cidr}（未保存；核对后点「应用并下发」）`);
  } catch (e) {
    toast(`自动获取学生 IP 失败: ${e}`, true);
  }
});

async function loadSettings() {
  try {
    const s = await invoke("get_settings");
    const sel = $("set-ip");
    if (!sel) return;
    const cur = s.advertiseIp || "";
    const opts = ['<option value="">不绑定（自动：学生用回包源地址）</option>'];
    for (const ip of s.localIps || []) {
      const tag = ip.wireless ? "无线" : ip.wired ? "有线" : "其他";
      opts.push(
        `<option value="${esc(ip.ip)}">${esc(ip.ip)}（${tag} · ${esc(ip.name || ip.desc || "")}）</option>`,
      );
    }
    sel.innerHTML = opts.join("");
    sel.value = cur;
    if (cur && sel.value !== cur) {
      // 绑定的 IP 现在不在本机列表里（比如换了网卡）：仍然显示出来，别悄悄丢掉。
      sel.insertAdjacentHTML("beforeend", `<option value="${esc(cur)}">${esc(cur)}（当前绑定，本机未检测到）</option>`);
      sel.value = cur;
    }
  } catch (e) {
    console.error("读取网络设置失败", e);
  }
}

/// 上机记录筛选下拉：机器（座位）= 座位档案里的全部机器 ∪ 窗口内出现过的座位；
/// 班级 = 窗口内上机记录对应场次名单里出现过的班级（roll_roster.class_name）。
// 上次加载「筛选候选」时的时间窗：只有首次/换时间窗/手动刷新才重建下拉，
// 定时刷新（6 秒）不碰下拉 —— 避免把老师正在选的筛选项冲掉。
let attendanceFiltersHours = null;
let attendanceFiltersBusy = false;

async function refreshAttendanceFilters() {
  const hours = Number($("at-hours").value);
  attendanceFiltersBusy = true;
  try {
    const f = await invoke("attendance_filters", { hours });
    const seatSel = $("at-seat");
    if (seatSel) {
      const cur = seatSel.value;
      // 只列这个时间窗里真的出现过的机器（来自 roll_claims 本身）：选任何一个都必然有记录。
      const vals = [...new Set(((f && f.seats) || []).map((x) => String(x).trim()).filter(Boolean))].sort(
        (a, b) => a.localeCompare(b, "zh-CN", { numeric: true }),
      );
      const want = vals.includes(cur) || !cur ? vals : [...vals, cur];
      const html =
        `<option value="">全部机器</option>` +
        want.map((v) => `<option value="${esc(v)}">${esc(v)}</option>`).join("");
      if (seatSel.innerHTML !== html) seatSel.innerHTML = html;
      seatSel.value = want.includes(cur) ? cur : "";
    }
    const classSel = $("at-class");
    if (classSel) {
      const cur = classSel.value;
      const vals = [
        ...new Set(((f && f.classes) || []).map((x) => String(x).trim()).filter(Boolean)),
      ];
      const want = vals.includes(cur) || !cur ? vals : [...vals, cur];
      const html =
        `<option value="">全部班级</option>` +
        want.map((v) => `<option value="${esc(v)}">${esc(v)}</option>`).join("");
      if (classSel.innerHTML !== html) classSel.innerHTML = html;
      classSel.value = want.includes(cur) ? cur : "";
    }
    attendanceFiltersHours = hours;
  } catch (e) {
    console.error("读取上机记录筛选项失败", e);
  } finally {
    attendanceFiltersBusy = false;
  }
}

async function refreshAttendance(forceFilters = false) {
  const hours = Number($("at-hours").value);
  // 先记住当前选择，再（必要时）重建下拉；重建也不会丢选择
  const seat = $("at-seat").value || null;
  const className = $("at-class").value || null;
  const tbody = $("at-table")?.querySelector("tbody");
  try {
    if (forceFilters || attendanceFiltersHours !== hours) await refreshAttendanceFilters(true);
    const rows = await invoke("attendance", {
      hours,
      limit: 500,
      seat,
      className,
    });
    if (!tbody) return;
    tbody.innerHTML =
      (rows && rows.length
        ? rows
            .map(
              (r) => `<tr>
          <td class="mono">${fmtTime(r.bucketMs)} ~ ${fmtTime(r.bucketEndMs).slice(11)}</td>
          <td>${esc(r.seat)}</td>
          <td>${esc(r.name)}</td>
          <td>${esc(r.className || "")}</td>
          <td class="mono">${fmtTime(r.ts)}</td>
          <td class="mono">${esc(r.sessionId)}</td>
        </tr>`,
            )
            .join("")
        : `<tr><td colspan="6" class="empty">${
            seat || className
              ? `没有符合当前筛选的上机记录（${[
                  seat ? "机器 " + esc(seat) : "",
                  className ? "班级 " + esc(className) : "",
                ]
                  .filter(Boolean)
                  .join(" + ")}）；可把对应下拉改回「全部」看全部记录`
              : "这段时间没有上机记录"
          }</td></tr>`);
  } catch (e) {
    if (tbody) {
      tbody.innerHTML = `<tr><td colspan="6" class="empty">读取上机记录失败：${esc(String(e))}</td></tr>`;
    }
    toast(`读取上机记录失败: ${e}`, true);
  }
}
// ---------------------------------------------------------------------------
// 导航与事件绑定
// ---------------------------------------------------------------------------

$("tabs").addEventListener("click", (e) => {
  const btn = e.target.closest("button[data-tab]");
  if (!btn) return;
  activeTab = btn.dataset.tab;
  document.querySelectorAll("#tabs button").forEach((b) => b.classList.remove("active"));
  btn.classList.add("active");
  document
    .querySelectorAll(".tab")
    .forEach((s) => s.classList.toggle("active", s.id === `tab-${activeTab}`));
  if (activeTab === "events") refreshEvents();
  // 切到浏览页时把排行和明细一起加载（以前只刷明细 → 排行一直「暂无数据」直到手动点刷新）
  if (activeTab === "browse") refreshBrowse();
  if (activeTab === "dns") refreshDnsAll();
  if (activeTab === "attendance") {
    // 每次切回上机记录页都重载一次筛选候选：刚点名产生的新座位/新班级/新名单能立刻出现在下拉里
    refreshAttendance(true);
    refreshRollcallReport();
  }
  if (activeTab === "classes") refreshClasses();
  if (activeTab === "timers") refreshTimers();
  if (activeTab === "scripts") refreshScripts();
  if (activeTab === "settings") {
    loadConfig();
    loadSettings();
    loadAdguard();
  }
});

$("btn-select-all").addEventListener("click", () => {
  seatsCache.filter((s) => s.online).forEach((s) => selected.add(s.seatId));
  updateSelInfo();
  renderSeats();
});

$("btn-block")?.addEventListener("click", toggleBlock);
$("btn-clear-sel").addEventListener("click", () => {
  selected.clear();
  updateSelInfo();
  renderSeats();
});

$("btn-msg").addEventListener("click", openMessage);
$("btn-restart").addEventListener("click", openRestart);
$("btn-clear-name").addEventListener("click", async () => {
  const seats = selSeats();
  try {
    const n = await invoke("clear_names", { seats });
    await refreshNames();
    renderSeats();
    toast(seats.length ? `已清除 ${n} 台姓名` : `已清除全部在线 ${n} 台姓名`);
  } catch (e) {
    toast(`清除姓名失败: ${e}`, true);
  }
});
$("btn-rollcall").addEventListener("click", openRollcall);
// 等待签到窗口被关掉后，不用重新发起点名：从主界面重新打开它。
$("btn-roll-wait").addEventListener("click", async () => {
  try {
    const active = await invoke("open_roll_wait");
    if (!active) toast("当前没有进行中的点名", true);
  } catch (e) {
    toast(`打开等待签到窗口失败: ${e}`, true);
  }
});
// 结束本轮点名（等待签到窗口里不再放结束按钮）：所有学生端点名窗口都会关闭。
$("btn-roll-end").addEventListener("click", async () => {
  try {
    const r = await invoke("end_rollcall");
    if (!r.ended) return toast("当前没有进行中的点名");
    toast(`已结束本轮点名，${r.sent} 台学生端的点名窗口已关闭`);
  } catch (e) {
    toast(`结束点名失败: ${e}`, true);
  }
});
$("btn-dismiss").addEventListener("click", () => openDismiss("shutdown"));
$("btn-dismiss-restart").addEventListener("click", () => openDismiss("restart"));

$("btn-lock").addEventListener("click", async () => {
  if (!selected.size) return toast("先选择座位（或全选在线）", true);
  try {
    const n = await invoke("send_command", {
      seats: selSeats(),
      command: { type: "lock_screen", on: true },
    });
    toast(`已锁定 ${n} 台`);
  } catch (e) {
    toast(`锁屏失败: ${e}`, true);
  }
});

$("set-save")?.addEventListener("click", async () => {
  try {
    const v = $("set-ip").value.trim();
    await invoke("apply_settings", { advertiseIp: v || null });
    $("set-note").textContent = v ? `已绑定 ${v}` : "已改为不绑定（自动）";
    toast("网络设置已保存，立即生效");
  } catch (e) {
    toast(`保存失败: ${e}`, true);
  }
});
$("ev-refresh").addEventListener("click", refreshEvents);
$("ev-level")?.addEventListener("change", refreshEvents);
$("at-refresh").addEventListener("click", () => refreshAttendance(true));
$("at-seat").addEventListener("change", () => refreshAttendance());
$("at-class").addEventListener("change", () => refreshAttendance());
$("at-hours").addEventListener("change", () => {
  attendanceFiltersHours = null;
  refreshAttendance(true);
});
/// 导出 CSV：**弹窗让老师选保存位置**。
///
/// 取消时后端返回空串 —— 那不是错误，别弹红字。
async function doExport(kind, hoursId) {
  try {
    const args = { kind, hours: Number($(hoursId).value) };
    // 上机记录导出跟随当前的机器/班级筛选
    if (kind === "attendance") {
      args.seat = $("at-seat")?.value || null;
      args.className = $("at-class")?.value || null;
    }
    // 事件导出跟随界面当前筛选：座位 / 类别 / 等级
    if (kind === "events") {
      args.seat = $("ev-seat")?.value || null;
      args.category = $("ev-cat")?.value || null;
      args.level = $("ev-level")?.value || null;
    }
    // 浏览导出跟随界面当前筛选：座位 / 多选域名（OR）/ 关键词（与明细表相同）
    if (kind === "browse") {
      args.seat = $("br-seat")?.value.trim() || null;
      args.keyword = $("br-kw")?.value.trim() || null;
      const hosts = rankEffectiveHosts();
      if (hosts.length) args.hosts = hosts;
    }
    // DNS 审计导出跟随当前筛选：时间窗（hours）/ 关键词 / 已选域名
    if (kind === "dns") {
      args.keyword = $("dns-kw")?.value.trim() || null;
      const hosts = [...dnsRankState.selected];
      if (hosts.length) args.hosts = hosts;
    }
    const path = await invoke("export_csv", args);
    if (!path) {
      toast("已取消导出");
      return;
    }
    toast(`已导出到 ${path}`);
  } catch (e) {
    toast(`导出失败: ${e}`, true);
  }
}

$("at-export").addEventListener("click", () => doExport("attendance", "at-hours"));
$("br-refresh").addEventListener("click", refreshBrowse);

// ---- 排行：排序按钮（点同一项切升/降序，默认 IDF 综合分降序） ----
$("rank-sorts")?.addEventListener("click", (e) => {
  const b = e.target.closest("button[data-sort]");
  if (!b) return;
  const key = b.dataset.sort;
  if (rankState.sortKey === key) {
    rankState.sortDir = -rankState.sortDir;
  } else {
    rankState.sortKey = key;
    rankState.sortDir = RANK_DEFAULT_DIR[key] || -1;
  }
  renderRank();
});

// ---- 排行：勾选 / 取消勾选域名（多选，OR）→ 联动过滤排行 + 明细 ----
$("rank-list")?.addEventListener("change", (e) => {
  const ck = e.target.closest("input.rk-ck");
  if (!ck) return;
  const host = ck.dataset.host || "";
  if (!host) return;
  if (ck.checked) rankState.selected.add(host);
  else rankState.selected.delete(host);
  rankState.showAll = false;
  renderRank();
  refreshBrowseDetail();
});

// ---- 排行：滚到底加载下一批（每次 80 行，直到全部显示） ----
$("rank-list")?.addEventListener(
  "scroll",
  () => {
    const el = $("rank-list");
    if (rankState.rendered < rankState.rows.length && el.scrollTop + el.clientHeight >= el.scrollHeight - 160) {
      pumpRankRows();
    }
  },
  { passive: true },
);

// ---- 排行：已选域名 tag 的 × 单条取消 ----
$("rank-tags")?.addEventListener("click", (e) => {
  const btn = e.target.closest("[data-remove]");
  if (!btn) return;
  rankState.selected.delete(btn.dataset.remove || "");
  rankState.showAll = false;
  renderRank();
  refreshBrowseDetail();
});

// ---- 排行：一键清空全部筛选（恢复全量排行与明细） ----
$("rank-clear")?.addEventListener("click", () => {
  rankState.selected.clear();
  rankState.showAll = false;
  $("br-host").value = "";
  renderRank();
  refreshBrowseDetail();
});

// ---- 排行：筛选生效时临时显示全部域名（方便继续勾选其他域名） ----
$("rank-showall")?.addEventListener("click", () => {
  rankState.showAll = !rankState.showAll;
  renderRank();
});

// ---- 排行：降权（百分比：每点一次综合分 ×0.8，持久化）与撤销权重修改 ----
/** 把 base 按点击次数乘系数：score = round3(base × factor^clicks)。 */
function browseDownweightedScore(base, clicks, factor = BROWSE_DOWNWEIGHT_FACTOR) {
  const n = Math.max(0, Number(clicks) || 0);
  return Math.round(Number(base || 0) * Math.pow(Number(factor) || BROWSE_DOWNWEIGHT_FACTOR, n) * 1000) / 1000;
}

/** 重排后尽量保持滚动位置与已展开的行数。 */
function rerenderRankKeepScroll() {
  const list = $("rank-list");
  const top = list ? list.scrollTop : 0;
  const prevRendered = rankState.rendered;
  renderRank();
  while (rankState.rendered < prevRendered && rankState.rendered < rankState.rows.length) pumpRankRows();
  if (list) list.scrollTop = top;
}

$("rank-list")?.addEventListener("click", async (e) => {
  const btn = e.target.closest("button[data-down]");
  if (!btn) return;
  const shape = btn.dataset.down || "";
  if (!shape) return;
  try {
    const r = await invoke("browse_downweight", { shape });
    const it = rankState.items.find((x) => String(x.url_shape || "") === shape);
    const factor = Number(r.factor) || BROWSE_DOWNWEIGHT_FACTOR;
    if (it) {
      it.downweight = Number(r.clicks) || (Number(it.downweight) || 0) + 1;
      const base = Number(it.base_score ?? it.score ?? 0);
      it.base_score = base;
      it.score = browseDownweightedScore(base, it.downweight, factor);
      if (!Array.isArray(it.reasons)) it.reasons = [];
      if (!it.reasons.includes("downweighted")) it.reasons.push("downweighted");
    }
    rerenderRankKeepScroll();
    if (it) {
      toast(`已降权：${it.host}（已降 ${it.downweight} 次，综合分 ×${Math.pow(factor, it.downweight).toFixed(2)}）`);
    }
  } catch (err) {
    toast(`降权失败: ${err}`, true);
  }
});

// 撤销权重修改：LIFO 撤销最近一次降权（不丢其它权重；可连续点，后端有历史栈）。
$("rank-undo-weight")?.addEventListener("click", async () => {
  try {
    const r = await invoke("browse_undo_downweight");
    if (!r?.undone) {
      toast("没有可撤销的权重修改");
      return;
    }
    const shape = String(r.shape || "");
    const clicks = Math.max(0, Number(r.clicks) || 0);
    const it = rankState.items.find((x) => String(x.url_shape || "") === shape);
    if (it) {
      it.downweight = clicks;
      const base = Number(it.base_score ?? it.score ?? 0);
      it.base_score = base;
      it.score = browseDownweightedScore(base, clicks);
      if (!Array.isArray(it.reasons)) it.reasons = [];
      if (clicks <= 0) it.reasons = it.reasons.filter((x) => x !== "downweighted");
      else if (!it.reasons.includes("downweighted")) it.reasons.push("downweighted");
    }
    rerenderRankKeepScroll();
    toast(`已撤销权重修改：${it ? it.host : shape}（${clicks > 0 ? `剩 ${clicks} 次降权` : "已恢复原始分数"}）`);
  } catch (err) {
    toast(`撤销权重修改失败: ${err}`, true);
  }
});

// 重置权重（在「策略 → 浏览 IDF 权重」里，会丢失全部权重）：需要 5 秒内再点一次确认。
let rankResetTimer = 0;
$("rank-reset-weights")?.addEventListener("click", async () => {
  const btn = $("rank-reset-weights");
  const note = $("rank-reset-note");
  if (!btn) return;
  if (btn.dataset.armed !== "1") {
    btn.dataset.armed = "1";
    btn.textContent = "再点一次确认重置（会丢失全部权重）";
    if (note) note.textContent = "重置会清空所有降权修改且无法撤销；请再点一次确认。";
    clearTimeout(rankResetTimer);
    rankResetTimer = setTimeout(() => {
      btn.dataset.armed = "";
      btn.textContent = "重置权重（清空全部降权修改）";
      if (note) note.textContent = "";
    }, 5000);
    return;
  }
  clearTimeout(rankResetTimer);
  btn.dataset.armed = "";
  try {
    const r = await invoke("browse_reset_downweights");
    for (const it of rankState.items) {
      it.downweight = 0;
      if (typeof it.base_score === "number") it.score = it.base_score;
      if (Array.isArray(it.reasons)) it.reasons = it.reasons.filter((x) => x !== "downweighted");
    }
    renderRank();
    const msg = `已重置权重：清除 ${Number(r.cleared) || 0} 条降权记录（撤销历史已清空）`;
    if (note) note.textContent = msg;
    toast(msg);
  } catch (err) {
    if (note) note.textContent = `重置权重失败: ${err}`;
    toast(`重置权重失败: ${err}`, true);
  } finally {
    btn.textContent = "重置权重（清空全部降权修改）";
  }
});

$("ev-seat").addEventListener("keydown", (e) => e.key === "Enter" && refreshEvents());
$("br-kw").addEventListener("keydown", (e) => e.key === "Enter" && refreshBrowse());
$("br-host").addEventListener("keydown", (e) => e.key === "Enter" && refreshBrowse());
$("br-seat").addEventListener("change", () => refreshBrowseDetail());
$("br-hours").addEventListener("change", () => refreshBrowse());

$("ev-export").addEventListener("click", () => doExport("events", "ev-hours"));

$("br-export").addEventListener("click", () => doExport("browse", "br-hours"));

// 浏览记录每行的「打开」：用系统默认浏览器打开那条链接。
$("br-table").addEventListener("click", async (e) => {
  const btn = e.target.closest("[data-open]");
  if (!btn) return;
  try {
    await invoke("open_url", { url: btn.dataset.open });
  } catch (err) {
    toast(`打开失败: ${err}`, true);
  }
});

$("cfg-save").addEventListener("click", saveConfig);
// 策略页顶部快捷导航：点一项滚到对应设置卡片。
$("settings-nav")?.addEventListener("click", (e) => {
  const b = e.target.closest("button[data-sec]");
  if (!b) return;
  const target = document.getElementById(b.dataset.sec);
  if (target) target.scrollIntoView({ behavior: "smooth", block: "start" });
});
$("cfg-save-top")?.addEventListener("click", saveConfig);
$("rc-mode")?.addEventListener("change", () => {});

// ---------------------------------------------------------------------------
// 班级（名册管理）
//
// 一个班 = 班级名 + 学生姓名。名单页支持「姓名,班级」两列入库：
// 批量导入时会自动按班级分组，导出点名结果时可带上班级。
// ---------------------------------------------------------------------------

let classesCache = [];

async function refreshClasses() {
  try {
    classesCache = await invoke("classes_list");
    const ul = $("cls-list");
    if (!ul) return;
    ul.innerHTML =
      classesCache
        .map(
          (c) =>
            `<li><button type="button" data-cls="${esc(c.name)}">${esc(c.name)} <span class="note">${c.count} 人</span></button></li>`,
        )
        .join("") || `<li class="note">还没有班级。填好名单后点「保存班级」。</li>`;
  } catch (e) {
    toast(`读取班级失败: ${e}`, true);
  }
}

$("cls-list")?.addEventListener("click", (e) => {
  const b = e.target.closest("[data-cls]");
  if (!b) return;
  const cls = classesCache.find((c) => c.name === b.dataset.cls);
  if (!cls) return;
  $("cls-name").value = cls.name;
  $("cls-names").value = (cls.names || []).join("\n");
  $("cls-note").textContent = `「${cls.name}」${cls.count} 人`;
});

$("cls-new")?.addEventListener("click", () => {
  $("cls-name").value = "";
  $("cls-names").value = "";
  $("cls-note").textContent = "新班级：填好名单后点「保存班级」";
  $("cls-name").focus();
});

$("cls-save")?.addEventListener("click", async () => {
  const name = $("cls-name").value.trim();
  if (!name) return toast("先填班级名", true);
  // 「姓名,班级」两列的写法：存到某个班时只取姓名列。
  const names = [
    ...new Set(
      $("cls-names")
        .value.split(/\r?\n/)
        .map((s) => s.trim().split(/[,，\t]/)[0].trim())
        .filter(Boolean),
    ),
  ];
  if (!names.length) return toast("名单是空的", true);
  try {
    const n = await invoke("class_save", { name, names });
    await refreshClasses();
    $("cls-note").textContent = `已保存「${name}」${n} 人`;
    toast(`已保存班级「${name}」${n} 人`);
  } catch (e) {
    toast(`保存失败: ${e}`, true);
  }
});

$("cls-del")?.addEventListener("click", async () => {
  const name = $("cls-name").value.trim();
  if (!name) return toast("先选/填要删除的班级名", true);
  if (!confirm(`删除班级「${name}」？`)) return;
  try {
    await invoke("class_delete", { name });
    await refreshClasses();
    $("cls-note").textContent = `已删除「${name}」`;
    toast(`已删除班级「${name}」`);
  } catch (e) {
    toast(`删除失败: ${e}`, true);
  }
});

// 「姓名,班级」批量入库：按班级分组、去重。
$("cls-merge")?.addEventListener("click", async () => {
  const lines = $("cls-names").value;
  if (!lines.trim()) return toast("先把名单贴进文本框", true);
  try {
    const r = await invoke("class_import", {
      lines,
      defaultClass: $("cls-name").value.trim() || null,
    });
    await refreshClasses();
    $("cls-note").textContent = `入库 ${r.parsed} 条，新增 ${r.added} 人`;
    toast(`入库 ${r.parsed} 条，新增 ${r.added} 人`);
  } catch (e) {
    toast(`入库失败: ${e}`, true);
  }
});

$("cls-import")?.addEventListener("click", () => $("cls-file").click());
$("cls-file")?.addEventListener("change", async () => {
  const f = $("cls-file").files && $("cls-file").files[0];
  if (!f) return;
  try {
    const text = decodeRosterBuffer(await f.arrayBuffer());
    $("cls-names").value = text.replace(/\r/g, "").replace(/^\u{feff}/, "").trim();
    $("cls-note").textContent =
      "已读入文件：点「批量入库（按 姓名,班级 分组）」或「保存班级」";
    toast("已读入 CSV");
  } catch (e) {
    toast(`读取文件失败: ${e}`, true);
  } finally {
    $("cls-file").value = "";
  }
});

// ---------------------------------------------------------------------------
// 点名结果：已签到 / 未签到（最近一场）
// ---------------------------------------------------------------------------
async function refreshRollcallReport() {
  try {
    const r = await invoke("rollcall_report", {});
    const title = $("rc-report-title");
    const sum = $("rc-report-summary");
    const signedBody = $("rc-signed-table")?.querySelector("tbody");
    const missingBody = $("rc-missing-table")?.querySelector("tbody");
    if (!title || !sum || !signedBody || !missingBody) return;
    if (!r.sessionId) {
      title.textContent = "本次点名";
      sum.textContent = "还没有点名记录";
      signedBody.innerHTML = "";
      missingBody.innerHTML = "";
      return;
    }
    title.textContent = `第 ${r.sessionId} 次点名`;
    sum.textContent =
      `应到 ${r.total} 人 · 已签到 ${r.signed.length} 人 · 未签到 ${r.missing.length} 人` +
      (r.hasRoster ? "" : "（这一场没有名单，只有一个签到记录）");
    signedBody.innerHTML =
      r.signed
        .map(
          (s) =>
            `<tr><td>${esc(s.name)}</td><td>${esc(s.class || "")}</td><td>${esc(s.seat)}</td><td class="mono">${fmtTime(s.ts)}</td></tr>`,
        )
        .join("") || `<tr><td colspan="4" class="empty">还没有人签到</td></tr>`;
    missingBody.innerHTML =
      r.missing
        .map((s) => `<tr><td>${esc(s.name)}</td><td>${esc(s.class || "")}</td></tr>`)
        .join("") || `<tr><td colspan="2" class="empty">没有未签到的人</td></tr>`;
  } catch (e) {
    toast(`读取点名结果失败: ${e}`, true);
  }
}

async function exportRollcall(kind) {
  try {
    const path = await invoke("export_rollcall", { sessionId: null, kind });
    if (!path) {
      toast("已取消导出");
      return;
    }
    toast(`已导出到 ${path}`);
  } catch (e) {
    toast(`导出失败: ${e}`, true);
  }
}

$("rc-export-signed")?.addEventListener("click", () => exportRollcall("signed"));
$("rc-export-missing")?.addEventListener("click", () => exportRollcall("missing"));

// ---------------------------------------------------------------------------
// 定时（定时下课关机 / 下课重启）
// ---------------------------------------------------------------------------

let timersCache = [];
let scriptsCache = [];

function timerScriptName(id) {
  const s = scriptsCache.find((x) => String(x.id) === String(id));
  return s ? s.name : `（找不到脚本 ${id || "未选"}）`;
}

function renderTimers() {
  const tbody = $("tm-table")?.querySelector("tbody");
  if (!tbody) return;
  tbody.innerHTML =
    timersCache
      .map(
        (t, i) => `<tr>
          <td class="mono">${esc(t.time)}</td>
          <td>${timerActionText(t.mode)}</td>
          <td>${esc(timerDaysText(t))}</td>
          <td>${t.seats && t.seats.length ? "不执行：" + t.seats.map(esc).join("、") : "全部执行"}</td>
          <td>${
            t.mode === "rollcall"
              ? `点名 · ${esc(t.roll_class || "无班级")} · ${t.roll_mode === "typed" ? "学生手写" : "从名单选择"}`
              : t.mode === "script"
                ? `脚本 · ${esc(timerScriptName(t.script_id))}`
              : esc(t.reason || "下课")
          }</td>
          <td><input type="checkbox" data-tm-enable="${i}" ${t.enabled ? "checked" : ""} /></td>
          <td><button class="ghost mini" data-tm-del="${i}">删除</button></td>
        </tr>`,
      )
      .join("") || `<tr><td colspan="7" class="empty">还没有定时任务</td></tr>`;
}

/// 重复的星期（ISO 1=周一 … 7=周日）：新配置看 days；老配置（days 为空）回退旧 repeat。
function timerDaysOf(t) {
  let d = Array.isArray(t.days)
    ? t.days.filter((n) => Number.isInteger(n) && n >= 1 && n <= 7)
    : [];
  if (!d.length) d = t.repeat === "weekdays" ? [1, 2, 3, 4, 5] : [1, 2, 3, 4, 5, 6, 7];
  return [...new Set(d)].sort((a, b) => a - b);
}

const TIMER_DAY_NAMES = ["一", "二", "三", "四", "五", "六", "日"];

function timerDaysText(t) {
  const d = timerDaysOf(t);
  if (d.length === 7) return "每天（周一~周日）";
  if (d.length === 5 && d.every((v, i) => v === i + 1)) return "工作日（周一~周五）";
  if (d.length === 2 && d[0] === 6 && d[1] === 7) return "周末（周六、周日）";
  return "每周" + d.map((v) => TIMER_DAY_NAMES[v - 1]).join("、");
}

function timerActionText(mode) {
  if (mode === "rollcall") return "点名";
  if (mode === "script") return "运行脚本";
  if (mode === "restart") return "下课重启";
  return "下课关机";
}

function timerDaysPicked() {
  return [...document.querySelectorAll("#tm-days input.tm-day:checked")]
    .map((x) => Number(x.value))
    .filter((n) => n >= 1 && n <= 7)
    .sort((a, b) => a - b);
}

// ---- 学生机白名单：下拉框 + 勾选面板（可多选）----
// 真正的多选状态仍存放在隐藏的 <select id="tm-seats" multiple>（添加/保存逻辑照旧读 selectedOptions），
// 界面上是一个按钮（实时汇总「多少台不执行」）+ 展开后的复选框列表。
function timerSelectedSeats() {
  const sel = $("tm-seats");
  return sel ? [...sel.selectedOptions].map((o) => o.value) : [];
}

function syncTimerSeatChecks() {
  const picked = new Set(timerSelectedSeats());
  document.querySelectorAll("#tm-seats-list input.tm-seat-ck").forEach((cb) => {
    cb.checked = picked.has(cb.value);
  });
}

function updateTimerSeatNote() {
  const picked = timerSelectedSeats();
  const label = $("tm-seats-label");
  if (label) {
    label.textContent = picked.length
      ? `学生机白名单：${picked.length} 台不执行（${picked.join("、")}）`
      : "学生机白名单：全部执行（未选）";
  }
  syncTimerSeatChecks();
}

/// 重建隐藏 select 的选项与下拉面板里的勾选项（只显示座位号，不跟学生姓名）。
function fillTimerSeatOptions() {
  const sel = $("tm-seats");
  if (!sel) return;
  const picked = new Set(timerSelectedSeats());
  const ids = seatsCache.map((s) => s.seatId).filter(Boolean);
  sel.innerHTML = ids.map((id) => `<option value="${esc(id)}">${esc(id)}</option>`).join("");
  for (const o of sel.options) if (picked.has(o.value)) o.selected = true;
  const list = $("tm-seats-list");
  if (list) {
    list.innerHTML = ids.length
      ? ids
          .map(
            (id) =>
              `<label class="tm-dd-item"><input type="checkbox" class="tm-seat-ck" value="${esc(id)}" ${picked.has(id) ? "checked" : ""} /><span>${esc(id)}</span></label>`,
          )
          .join("")
      : `<div class="note" style="padding:6px">还没有座位档案</div>`;
  }
  updateTimerSeatNote();
}

/// 点名班级下拉：来自「班级」页保存的名册（classes_list）。
async function refreshTimerRollClasses() {
  const sel = $("tm-roll-class");
  if (!sel) return;
  const cur = sel.value;
  try {
    const list = (await invoke("classes_list")) || [];
    sel.innerHTML =
      `<option value="">（不选班级）</option>` +
      list
        .map(
          (c) =>
            `<option value="${esc(c.name)}">${esc(c.name)}（${Number(c.count) || 0} 人）</option>`,
        )
        .join("");
    sel.value = list.some((c) => c.name === cur) ? cur : "";
  } catch (e) {
    console.error("读取班级列表失败", e);
  }
}

/// 动作 = 点名 时显示「点名班级 / 点名形态」并隐藏「提示」；其它动作相反。
function renderTimerModeFields() {
  const mode = $("tm-mode")?.value;
  const isRoll = mode === "rollcall";
  const isScript = mode === "script";
  for (const id of ["tm-roll-class-wrap", "tm-roll-mode-wrap"]) {
    const el = $(id);
    if (el) el.hidden = !isRoll;
  }
  const sw = $("tm-script-wrap");
  if (sw) sw.hidden = !isScript;
  const rw = $("tm-reason-wrap");
  if (rw) rw.hidden = isRoll || isScript;
}

async function refreshTimerScripts() {
  const sel = $("tm-script");
  if (!sel) return;
  const cur = sel.value;
  try {
    const r = await invoke("get_scripts");
    scriptsCache = r?.scripts || r || [];
    sel.innerHTML =
      `<option value="">（先在脚本页保存脚本）</option>` +
      scriptsCache
        .map((s) => `<option value="${esc(s.id)}">${esc(s.name)}（${esc(s.id)}）</option>`)
        .join("");
    sel.value = scriptsCache.some((s) => String(s.id) === cur) ? cur : "";
  } catch (e) {
    console.error("读取脚本列表失败", e);
  }
}

async function refreshTimers() {
  try {
    const s = await invoke("get_settings");
    timersCache = (s.timers || []).slice();
    fillTimerSeatOptions();
    refreshTimerRollClasses();
    await refreshTimerScripts();
    renderTimerModeFields();
    const nowEl = $("tm-now");
    if (nowEl) {
      nowEl.textContent = `本机时间 ${s.now || "—"} · 定时任务 ${timersCache.length} 条` +
        (s.autoConfirmRoll ? " · 点名自动确认：开" : "");
    }
    renderTimers();
  } catch (e) {
    toast(`读取定时任务失败: ${e}`, true);
  }
}

async function saveTimers() {
  try {
    const r = await invoke("save_timers", { timers: timersCache });
    timersCache = (r.timers || timersCache).slice();
    renderTimers();
    toast(`已保存 ${timersCache.length} 条定时任务`);
  } catch (e) {
    toast(`保存定时任务失败: ${e}`, true);
  }
}

$("tm-add")?.addEventListener("click", async () => {
  const time = $("tm-time").value.trim();
  if (!/^([01]?\d|2[0-3]):[0-5]\d$/.test(time)) return toast("时间格式应为 HH:MM", true);
  const days = timerDaysPicked();
  if (!days.length) return toast("重复至少要选一天（周一~周日）", true);
  const mode = $("tm-mode").value;
  const rollMode = $("tm-roll-mode")?.value || "pick";
  const rollClass = $("tm-roll-class")?.value || "";
  const scriptId = $("tm-script")?.value || "";
  if (mode === "rollcall" && rollMode === "pick" && !rollClass) {
    return toast("点名（从名单选择）要先选一个班级", true);
  }
  if (mode === "script" && !scriptId) {
    return toast("运行脚本要先在「脚本」页保存脚本并选择一个脚本", true);
  }
  const repeat =
    days.length === 7
      ? "daily"
      : days.length === 5 && days.every((v, i) => v === i + 1)
        ? "weekdays"
        : "custom";
  const seatsSel = $("tm-seats");
  const seats = seatsSel ? [...seatsSel.selectedOptions].map((o) => o.value) : [];
  timersCache.push({
    id: "",
    time,
    mode,
    repeat,
    days,
    seats,
    enabled: true,
    reason: mode === "rollcall" || mode === "script" ? "" : $("tm-reason").value.trim(),
    roll_mode: mode === "rollcall" ? rollMode : "",
    roll_class: mode === "rollcall" ? rollClass : "",
    script_id: mode === "script" ? scriptId : "",
  });
  await saveTimers();
  $("tm-reason").value = "";
  if (seatsSel) for (const o of seatsSel.options) o.selected = false;
  updateTimerSeatNote();
});

// 白名单下拉：按钮开合 / 面板勾选 / 点外面关掉 / 清空
$("tm-seats-btn")?.addEventListener("click", (e) => {
  e.stopPropagation();
  const panel = $("tm-seats-panel");
  if (!panel) return;
  const show = panel.hidden;
  panel.hidden = !show;
  $("tm-seats-btn")?.setAttribute("aria-expanded", show ? "true" : "false");
});
$("tm-seats-list")?.addEventListener("change", (e) => {
  const cb = e.target.closest("input.tm-seat-ck");
  if (!cb) return;
  const sel = $("tm-seats");
  for (const o of sel.options) if (o.value === cb.value) o.selected = cb.checked;
  updateTimerSeatNote();
});
document.addEventListener("click", (e) => {
  const dd = $("tm-seats-dd");
  const panel = $("tm-seats-panel");
  if (panel && !panel.hidden && dd && !dd.contains(e.target)) {
    panel.hidden = true;
    $("tm-seats-btn")?.setAttribute("aria-expanded", "false");
  }
});
$("tm-seats-clear")?.addEventListener("click", () => {
  const sel = $("tm-seats");
  if (sel) for (const o of sel.options) o.selected = false;
  updateTimerSeatNote();
});
$("tm-mode")?.addEventListener("change", () => {
  renderTimerModeFields();
  if ($("tm-mode")?.value === "script") refreshTimerScripts();
});

// 重复：周一~周日快捷按钮
$("tm-days-all")?.addEventListener("click", () => {
  document.querySelectorAll("#tm-days input.tm-day").forEach((cb) => (cb.checked = true));
});
$("tm-days-week")?.addEventListener("click", () => {
  document.querySelectorAll("#tm-days input.tm-day").forEach((cb, i) => (cb.checked = i < 5));
});

$("tm-table")?.addEventListener("click", async (e) => {
  const del = e.target.closest("[data-tm-del]");
  if (!del) return;
  timersCache.splice(Number(del.dataset.tmDel), 1);
  await saveTimers();
});

$("tm-table")?.addEventListener("change", async (e) => {
  const cb = e.target.closest("[data-tm-enable]");
  if (!cb) return;
  const i = Number(cb.dataset.tmEnable);
  if (timersCache[i]) timersCache[i].enabled = cb.checked;
  await saveTimers();
});

$("tm-refresh")?.addEventListener("click", refreshTimers);

// ---------------------------------------------------------------------------
// 脚本页：教师端保存 / 下发 / 手动运行；开机与定时触发分别由学生端/定时线程执行
// ---------------------------------------------------------------------------
let scriptEditingId = "";

function setScriptNote(msg) {
  const n = $("sc-note");
  if (n) n.textContent = msg || "";
}

function newScriptEditor() {
  scriptEditingId = "";
  if ($("sc-name")) $("sc-name").value = "";
  if ($("sc-boot")) $("sc-boot").checked = false;
  if ($("sc-content")) $("sc-content").value = "";
  if ($("sc-id")) $("sc-id").textContent = "（保存后生成）";
  setScriptNote("");
}

function editScriptToEditor(id) {
  const s = scriptsCache.find((x) => String(x.id) === String(id));
  if (!s) return;
  scriptEditingId = s.id;
  $("sc-name").value = s.name || "";
  $("sc-boot").checked = !!s.run_on_boot;
  $("sc-content").value = s.content || "";
  $("sc-id").textContent = s.id;
  setScriptNote(`正在编辑 ${s.id}（修改后点「保存并下发」）`);
  window.scrollTo({ top: 0, behavior: "smooth" });
}

function renderScripts() {
  const tbody = $("sc-table")?.querySelector("tbody");
  if (!tbody) return;
  tbody.innerHTML = scriptsCache.length
    ? scriptsCache
        .map(
          (s) => `<tr>
            <td>${esc(s.name)}</td>
            <td class="mono">${esc(s.id)}</td>
            <td>${s.run_on_boot ? "是（每次开机）" : "否"}</td>
            <td>
              <button type="button" class="ghost mini" data-sc-edit="${esc(s.id)}">编辑</button>
              <button type="button" class="ghost mini" data-sc-run="${esc(s.id)}">立即运行</button>
              <button type="button" class="ghost mini" data-sc-del="${esc(s.id)}">删除</button>
            </td>
          </tr>`,
        )
        .join("")
    : `<tr><td colspan="4" class="empty">还没有脚本；填写名称和内容后点「保存并下发」</td></tr>`;
}

async function refreshScripts() {
  try {
    const r = await invoke("get_scripts");
    scriptsCache = r?.scripts || [];
    const st = $("sc-status");
    if (st) st.textContent = `共 ${scriptsCache.length} 个脚本 · 策略 r${r?.rev ?? "?"}`;
    renderScripts();
    refreshTimerScripts();
    if (scriptEditingId && !scriptsCache.some((s) => s.id === scriptEditingId)) newScriptEditor();
  } catch (e) {
    toast(`读取脚本失败: ${e}`, true);
  }
}

async function saveScriptList(next, okMsg) {
  const r = await invoke("save_scripts", { scripts: next });
  scriptsCache = r.scripts || [];
  const st = $("sc-status");
  if (st) st.textContent = `共 ${scriptsCache.length} 个脚本 · 策略 r${r.rev}`;
  renderScripts();
  refreshTimerScripts();
  if (okMsg) toast(`${okMsg}（策略 r${r.rev}，在线 ${Number(r.sent) || 0} 台已收到配置）`);
  return r;
}

/** 危险/影响多台机器的按钮：4 秒内再点一次才执行。 */
function armButton(btn, armedLabel, resetLabel, fn) {
  if (btn.dataset.armed === "1") {
    btn.dataset.armed = "";
    btn.textContent = resetLabel;
    fn();
    return;
  }
  btn.dataset.armed = "1";
  btn.textContent = armedLabel;
  clearTimeout(Number(btn.dataset.armTimer || 0));
  btn.dataset.armTimer = String(
    setTimeout(() => {
      if (btn.dataset.armed === "1") {
        btn.dataset.armed = "";
        btn.textContent = resetLabel;
      }
    }, 4000),
  );
}

$("sc-new")?.addEventListener("click", newScriptEditor);
$("sc-refresh")?.addEventListener("click", refreshScripts);

$("sc-save")?.addEventListener("click", async () => {
  const name = $("sc-name").value.trim();
  const content = $("sc-content").value;
  const boot = !!$("sc-boot").checked;
  if (!name) return toast("请填写脚本名称", true);
  if (content.length > 20000) return toast("脚本内容过长（最多 20000 字符）", true);
  if (!content.trim()) return toast("脚本内容不能为空", true);
  if (scriptsCache.length >= 50 && !scriptEditingId) return toast("脚本最多 50 个，请先删除不用的", true);
  let id = scriptEditingId;
  if (!id) {
    id = "s" + Date.now().toString(36);
    let n = 2;
    while (scriptsCache.some((s) => s.id === id)) id = "s" + Date.now().toString(36) + "_" + n++;
  }
  const def = { id, name, content, run_on_boot: boot };
  if (!scriptEditingId) {
    const btn = $("sc-save");
    // 新脚本带开机触发会影响多台学生机：要求再点一次确认。
    if (boot && btn.dataset.armed !== "1") {
      armButton(btn, "再点一次：保存并下发（含开机触发）", "保存并下发", () => $("sc-save").click());
      return;
    }
  }
  const next = scriptsCache.map((s) => ({ ...s }));
  const i = next.findIndex((s) => s.id === id);
  if (i >= 0) next[i] = def;
  else next.push(def);
  try {
    const r = await saveScriptList(next, `已保存并下发脚本「${name}」`);
    scriptEditingId = id;
    $("sc-id").textContent = id;
    setScriptNote(`已保存「${name}」（${id}，策略 r${r.rev}）`);
  } catch (e) {
    toast(`保存脚本失败: ${e}`, true);
  }
});

function notifyRunResult(r, id) {
  const name = r?.name || id;
  toast(`已手动触发「${name}」：下发 ${Number(r?.sent) || 0}/${Number(r?.online) || 0} 台在线座位；执行结果会以「脚本」事件回报`);
  if (!Number(r?.sent)) toast(`当前没有在线座位，未下发「${name}」`, true);
}

$("sc-run")?.addEventListener("click", (e) => {
  const btn = e.currentTarget;
  if (!scriptEditingId) return toast("请先选中一个已保存的脚本，再手动运行", true);
  armButton(btn, "再点一次：立即在全部在线座位运行", "在全部在线座位运行", async () => {
    try {
      notifyRunResult(await invoke("run_script", { scriptId: scriptEditingId }), scriptEditingId);
    } catch (err) {
      toast(`运行脚本失败: ${err}`, true);
    }
  });
});

$("sc-delete")?.addEventListener("click", (e) => {
  const btn = e.currentTarget;
  const id = scriptEditingId;
  if (!id) return toast("当前没有选中的已保存脚本", true);
  armButton(btn, "再点一次：确认删除并重新下发", "删除这个脚本", async () => {
    try {
      const next = scriptsCache.filter((s) => s.id !== id).map((s) => ({ ...s }));
      await saveScriptList(next, `已删除脚本 ${id}`);
      newScriptEditor();
    } catch (err) {
      toast(`删除脚本失败: ${err}`, true);
    }
  });
});

$("sc-table")?.addEventListener("click", async (e) => {
  const edit = e.target.closest("[data-sc-edit]");
  if (edit) return editScriptToEditor(edit.dataset.scEdit);
  const del = e.target.closest("[data-sc-del]");
  if (del) {
    const id = del.dataset.scDel;
    armButton(del, "再点确认", "删除", async () => {
      try {
        const next = scriptsCache.filter((s) => s.id !== id).map((s) => ({ ...s }));
        await saveScriptList(next, `已删除脚本 ${id}`);
        if (scriptEditingId === id) newScriptEditor();
      } catch (err) {
        toast(`删除脚本失败: ${err}`, true);
      }
    });
    return;
  }
  const run = e.target.closest("[data-sc-run]");
  if (run) {
    const id = run.dataset.scRun;
    armButton(run, "再点：下发运行", "立即运行", async () => {
      try {
        notifyRunResult(await invoke("run_script", { scriptId: id }), id);
      } catch (err) {
        toast(`运行脚本失败: ${err}`, true);
      }
    });
  }
});
// 定时刷新：座位与统计每 3 秒，当前页表格每 6 秒。
setInterval(async () => {
  await refreshRollPending();
  await refreshSeats();
  await refreshStats();
  await refreshBlockChip();
  if (activeTab === "seats") await refreshNames();
}, 3000);

setInterval(() => {
  if (activeTab === "events") refreshEvents();
  // 自动刷新只刷明细表：排行列表不动（保持滚动位置和已选域名）；点「刷新」才重拉排行
  if (activeTab === "browse") refreshBrowseDetail();
  if (activeTab === "dns") {
    refreshDnsLog();
    maybeAutoSyncDns();
  }
  if (activeTab === "attendance") {
    refreshAttendance();
    refreshRollcallReport();
  }
}, 6000);

(async () => {
  await refreshRollPending();
  await refreshStats();
  await refreshSeats();
  await refreshBlockChip();
  await refreshNames();
  renderSeats();
})();

// ===========================================================================
// AdGuard Home DNS 查询审计页
//   独立数据源（AdGuard /control/querylog）→ SQLite dns_queries → 域名 IDF 排行。
//   评分公式直接用后端 browse_rank::{smooth_idf,damp_idf,composite_score}（与浏览排行同一套）；
//   排序/勾选置顶/分块渲染复用上面 rankSortRows 的同一套逻辑。
// ===========================================================================
const DNS_CHUNK = 80;
const DNS_SORT_DEFAULT_DIR = { score: -1, visits: -1, seats: -1, host: 1 };
// 自动同步状态（打开 DNS 审计页期间生效；手动同步始终可用）
const adguardAuto = { auto: false, mins: 5, last: 0, busy: false };
const dnsRankState = {
  items: [],
  sortKey: "score",
  sortDir: -1,
  selected: new Set(),
  rows: [],
  rendered: 0,
};

function dnsVisibleRows() {
  return rankSortRows(
    dnsRankState.items.slice(),
    dnsRankState.sortKey,
    dnsRankState.sortDir,
    dnsRankState.selected,
  );
}

function dnsRowHtml(it) {
  const host = String(it.host || "");
  const checked = dnsRankState.selected.has(host) ? " checked" : "";
  const sel = dnsRankState.selected.has(host) ? " sel" : "";
  const reasons = (it.reasons || [])
    .map((r) => `<span class="rk-tag" title="命中原因：${esc(r)}">${esc(r)}</span>`)
    .join("");
  return `<div class="rk-row${sel}" data-host="${esc(host)}">
    <label class="rk-check" title="勾选这个域名筛选（可多选）"><input type="checkbox" class="rk-ck" data-host="${esc(host)}"${checked} /></label>
    <div class="rk-main">
      <div class="rk-line1"><span class="rk-host" title="${esc(host)}">${esc(host)}</span><span class="rk-score" title="IDF 综合分（与浏览排行共用 composite_score：0.65·形态IDF + 0.35·域名IDF + 0.05·ln(1+次数)；DNS 只有域名一种粒度，两个 IDF 相同）">${Number(it.score || 0).toFixed(2)}</span></div>
      <div class="rk-meta"><span>查 ${Number(it.visits) || 0}</span><span>${Number(it.seats) || 0} 个客户端</span><span>域名IDF ${Number(it.host_idf || 0).toFixed(2)}</span>${reasons}</div>
    </div>
  </div>`;
}

function renderDnsRankSort() {
  document.querySelectorAll("#dns-rank-sorts button[data-sort]").forEach((b) => {
    const on = b.dataset.sort === dnsRankState.sortKey;
    b.classList.toggle("on", on);
    const arrow = b.querySelector("i");
    if (arrow) arrow.textContent = on ? (dnsRankState.sortDir === -1 ? "↓" : "↑") : "";
    b.title = on
      ? dnsRankState.sortDir === -1
        ? "当前降序，点击切升序"
        : "当前升序，点击切降序"
      : "点击按这一项排序";
  });
}

function renderDnsRankFilter() {
  const sel = [...dnsRankState.selected];
  const tags = $("dns-rank-tags");
  if (tags) {
    tags.innerHTML = sel.length
      ? sel
          .map(
            (h) =>
              `<span class="rk-chip" data-host="${esc(h)}">${esc(h)}<button type="button" class="rk-x" data-remove="${esc(h)}" aria-label="取消 ${esc(h)}" title="取消这个域名筛选">×</button></span>`,
          )
          .join("")
      : `<span class="rk-none">（未选，显示全部域名）</span>`;
  }
  const clear = $("dns-rank-clear");
  if (clear) clear.hidden = sel.length === 0;
}

function pumpDnsRankRows() {
  const list = $("dns-rank-list");
  if (!list || dnsRankState.rendered >= dnsRankState.rows.length) return;
  const end = Math.min(dnsRankState.rows.length, dnsRankState.rendered + DNS_CHUNK);
  let html = "";
  for (let i = dnsRankState.rendered; i < end; i++) html += dnsRowHtml(dnsRankState.rows[i]);
  list.insertAdjacentHTML("beforeend", html);
  dnsRankState.rendered = end;
  const more = $("dns-rk-more");
  if (more) {
    more.textContent =
      dnsRankState.rendered < dnsRankState.rows.length
        ? `已显示 ${dnsRankState.rendered} / ${dnsRankState.rows.length} 条 · 向下滚动加载更多`
        : dnsRankState.rows.length > DNS_CHUNK
          ? `已全部显示（${dnsRankState.rows.length} 条）`
          : "";
  }
}

function renderDnsRank() {
  const list = $("dns-rank-list");
  if (!list) return;
  dnsRankState.rows = dnsVisibleRows();
  dnsRankState.rendered = 0;
  list.scrollTop = 0;
  list.innerHTML = "";
  renderDnsRankSort();
  renderDnsRankFilter();
  const count = $("dns-rank-count");
  if (count) {
    count.textContent = dnsRankState.rows.length
      ? dnsRankState.selected.size
        ? `已选 ${dnsRankState.selected.size} 个域名（置顶）· 共 ${dnsRankState.rows.length} 条，明细只看已选`
        : `共 ${dnsRankState.rows.length} 条`
      : "";
  }
  if (!dnsRankState.rows.length) {
    list.innerHTML = `<div class="empty">暂无数据（点「从 AdGuard 同步」拉取查询日志）</div>`;
    const more = $("dns-rk-more");
    if (more) more.textContent = "";
    return;
  }
  pumpDnsRankRows();
}

async function refreshDnsRank() {
  try {
    const hours = Number($("dns-hours")?.value || 24);
    const items = await invoke("adguard_idf", { hours, limit: null });
    dnsRankState.items = Array.isArray(items) ? items : [];
    // 已选域名若不在当前排行（时间窗内没出现过）就取消勾选，避免明细被一个看不见的筛选卡住
    for (const h of [...dnsRankState.selected]) {
      if (!dnsRankState.items.some((it) => it.host === h)) dnsRankState.selected.delete(h);
    }
    renderDnsRank();
  } catch (e) {
    dnsRankState.items = [];
    renderDnsRank();
    toast(`读取 DNS 排行失败: ${e}`, true);
  }
}

async function refreshDnsLog() {
  try {
    const hours = Number($("dns-hours")?.value || 24);
    const args = {
      hours,
      keyword: $("dns-kw")?.value.trim() || null,
      limit: 500,
    };
    const hosts = [...dnsRankState.selected];
    if (hosts.length) args.hosts = hosts;
    const rows = await invoke("adguard_log", args);
    const tbody = $("dns-table")?.querySelector("tbody");
    if (tbody) {
      tbody.innerHTML =
        (Array.isArray(rows) ? rows : [])
          .map(
            (r) => `<tr>
              <td class="mono">${fmtTime(r.ts)}</td>
              <td>${esc(r.client || "—")}</td>
              <td>${esc(r.domain)}</td>
              <td>${esc(r.qtype || "")}</td>
            </tr>`,
          )
          .join("") ||
        `<tr><td colspan="4" class="empty">没有匹配的 DNS 查询（先点「从 AdGuard 同步」拉取）</td></tr>`;
    }
    const status = $("dns-status");
    if (status && status.dataset.synced !== "1") {
      status.textContent = `明细 ${Array.isArray(rows) ? rows.length : 0} 条（最多显示 500）· 本地已同步数据`;
    }
  } catch (e) {
    toast(`读取 DNS 明细失败: ${e}`, true);
  }
}

async function refreshDnsAll() {
  const status = $("dns-status");
  if (status) status.dataset.synced = "";
  await refreshDnsRank();
  await refreshDnsLog();
}

$("dns-refresh")?.addEventListener("click", refreshDnsAll);
$("dns-export")?.addEventListener("click", () => doExport("dns", "dns-hours"));
$("dns-hours")?.addEventListener("change", refreshDnsAll);
$("dns-kw")?.addEventListener("keydown", (e) => {
  if (e.key === "Enter") refreshDnsLog();
});
$("dns-sync")?.addEventListener("click", async () => {
  const btn = $("dns-sync");
  const status = $("dns-status");
  if (btn) btn.disabled = true;
  if (status) {
    status.dataset.synced = "1";
    status.textContent = "正在从 AdGuard Home 同步…";
  }
  try {
    const r = await invoke("adguard_sync");
    const msg = `同步完成：拉取 ${r.fetched ?? 0} 条，新增 ${r.inserted ?? 0} 条，本地共 ${r.total ?? 0} 条`;
    if (status) status.textContent = msg;
    adguardAuto.last = Date.now();
    toast(msg);
    await refreshDnsAll();
    if (status) {
      status.dataset.synced = "1";
      status.textContent = msg;
    }
  } catch (e) {
    if (status) status.textContent = `同步失败: ${e}`;
    toast(`AdGuard 同步失败: ${e}`, true);
  } finally {
    if (btn) btn.disabled = false;
  }
});
$("dns-rank-sorts")?.addEventListener("click", (e) => {
  const b = e.target.closest("button[data-sort]");
  if (!b) return;
  const key = b.dataset.sort;
  if (dnsRankState.sortKey === key) dnsRankState.sortDir = -dnsRankState.sortDir;
  else {
    dnsRankState.sortKey = key;
    dnsRankState.sortDir = DNS_SORT_DEFAULT_DIR[key] ?? -1;
  }
  renderDnsRank();
});
$("dns-rank-list")?.addEventListener("change", (e) => {
  const cb = e.target.closest("input.rk-ck");
  if (!cb) return;
  const host = cb.dataset.host || "";
  if (cb.checked) dnsRankState.selected.add(host);
  else dnsRankState.selected.delete(host);
  renderDnsRank();
  refreshDnsLog();
});
$("dns-rank-tags")?.addEventListener("click", (e) => {
  const b = e.target.closest("[data-remove]");
  if (!b) return;
  dnsRankState.selected.delete(b.dataset.remove);
  renderDnsRank();
  refreshDnsLog();
});
$("dns-rank-clear")?.addEventListener("click", () => {
  dnsRankState.selected.clear();
  renderDnsRank();
  refreshDnsLog();
});
$("dns-rank-list")?.addEventListener("scroll", () => {
  const l = $("dns-rank-list");
  if (l && l.scrollTop + l.clientHeight >= l.scrollHeight - 40) pumpDnsRankRows();
});

// ---- AdGuard 设置（策略页 → AdGuard DNS） ----
async function loadAdguard() {
  try {
    const a = await invoke("get_adguard");
    if ($("ag-url")) $("ag-url").value = a?.url || "";
    if ($("ag-user")) $("ag-user").value = a?.username || "";
    if ($("ag-pass")) $("ag-pass").value = a?.password || "";
    if ($("ag-limit")) $("ag-limit").value = a?.limit || 1000;
    if ($("ag-auto")) $("ag-auto").checked = !!a?.auto_sync;
    if ($("ag-mins")) $("ag-mins").value = a?.sync_mins || 5;
    adguardAuto.auto = !!a?.auto_sync;
    adguardAuto.mins = Number(a?.sync_mins) || 5;
  } catch (_) {}
}

$("ag-save")?.addEventListener("click", async () => {
  const note = $("ag-note");
  try {
    const limit = Number($("ag-limit")?.value) || 1000;
    const syncMins = Number($("ag-mins")?.value) || 5;
    const autoSync = !!$("ag-auto")?.checked;
    const saved = await invoke("save_adguard", {
      adguard: {
        url: $("ag-url").value.trim(),
        username: $("ag-user").value.trim(),
        password: $("ag-pass").value,
        limit,
        auto_sync: autoSync,
        sync_mins: syncMins,
      },
    });
    if ($("ag-url")) $("ag-url").value = saved.url || "";
    if ($("ag-limit")) $("ag-limit").value = saved.limit || 1000;
    if ($("ag-auto")) $("ag-auto").checked = !!saved.auto_sync;
    if ($("ag-mins")) $("ag-mins").value = saved.sync_mins || 5;
    adguardAuto.auto = !!saved.auto_sync;
    adguardAuto.mins = Number(saved.sync_mins) || 5;
    if (note) note.textContent = "已保存。可点「测试连接」，或到「DNS 审计」页点「从 AdGuard 同步」。";
    toast("AdGuard 设置已保存");
  } catch (e) {
    if (note) note.textContent = `保存失败: ${e}`;
    toast(`保存 AdGuard 设置失败: ${e}`, true);
  }
});

$("ag-test")?.addEventListener("click", async () => {
  const note = $("ag-note");
  if (note) note.textContent = "正在连接 AdGuard Home…";
  try {
    const r = await invoke("adguard_test", {
      url: $("ag-url").value.trim(),
      username: $("ag-user").value.trim(),
      password: $("ag-pass").value,
    });
    if (note) {
      note.textContent = `连接成功：拉到 ${r.count} 条${r.sample ? `（例如 ${r.sample}）` : "（查询日志为空）"}`;
    }
  } catch (e) {
    if (note) note.textContent = `连接失败: ${e}`;
  }
});

// 自动同步：只在「DNS 审计」页打开时由 6 秒定时器触发检查（到间隔就拉一次，失败不刷 toast）。
async function maybeAutoSyncDns() {
  if (!adguardAuto.auto || adguardAuto.busy) return;
  const now = Date.now();
  if (now - adguardAuto.last < Math.max(1, adguardAuto.mins) * 60000) return;
  adguardAuto.busy = true;
  adguardAuto.last = now;
  const status = $("dns-status");
  try {
    const r = await invoke("adguard_sync");
    const msg = `自动同步完成：拉取 ${r.fetched ?? 0} 条，新增 ${r.inserted ?? 0} 条，本地共 ${r.total ?? 0} 条`;
    if (status) {
      status.dataset.synced = "1";
      status.textContent = msg;
    }
    await refreshDnsAll();
    if (status) {
      status.dataset.synced = "1";
      status.textContent = msg;
    }
  } catch (e) {
    if (status) {
      status.dataset.synced = "1";
      status.textContent = `自动同步失败: ${e}`;
    }
  } finally {
    adguardAuto.busy = false;
  }
}
