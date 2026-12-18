// 信息条外观：文字颜色模式。
//
// **由教师端策略统一下发**：服务把 Config 推给界面（Rust bridge 缓存并广播
// appearance-changed 事件）；页面加载时先用 overlay_state 里的快照补一次。
// 前端只负责把 { taskbar:{mode,color}, desktop:{mode,color} } 套到 CSS 变量上。
//
// 模式：dark(深色) / light(浅色) / fixed(固定颜色) / rainbow(炫彩)

const CLADM_APPEARANCE = (() => {
  const MODES = ["dark", "light", "fixed", "rainbow"];
  const PRESET = {
    dark: { fg: "#0f172a", accent: "#2563eb", dim: "#64748b" },
    light: { fg: "#f8fafc", accent: "#bfdbfe", dim: "#cbd5e1" },
  };
  const COLOR_RE = /^#[0-9a-fA-F]{3}$|^#[0-9a-fA-F]{6}$|^#[0-9a-fA-F]{8}$/;

  function defaults() {
    return {
      taskbar: { mode: "light", color: "#ffffff" },
      desktop: { mode: "dark", color: "#0f172a" },
      // 常驻提示横幅的字体（任务栏横向 / 桌面纵向共用）：默认 20px 金色
      hint: { size: 20, taskbar_size: 14, color: "#ffd700", family: "" },
    };
  }

  /** 把任意输入规整成 { taskbar:{mode,color}, desktop:{mode,color} }。 */
  function normalize(raw) {
    const out = defaults();
    for (const which of ["taskbar", "desktop"]) {
      const s = raw && raw[which];
      if (!s || typeof s !== "object") continue;
      if (MODES.includes(s.mode)) out[which].mode = s.mode;
      if (typeof s.color === "string" && COLOR_RE.test(s.color)) out[which].color = s.color;
    }
    const h = raw && raw.hint;
    if (h && typeof h === "object") {
      const sz = Number(h.size);
      if (Number.isFinite(sz)) out.hint.size = Math.min(72, Math.max(10, Math.round(sz)));
      const tsz = Number(h.taskbar_size);
      if (Number.isFinite(tsz)) out.hint.taskbar_size = Math.min(72, Math.max(10, Math.round(tsz)));
      if (typeof h.color === "string" && COLOR_RE.test(h.color)) out.hint.color = h.color;
      if (typeof h.family === "string") out.hint.family = h.family.trim().slice(0, 80);
    }
    return out;
  }

  /** 把外观设置应用到当前窗口；which = "taskbar" 或 "desktop"。 */
  function apply(which, raw) {
    const root = document.documentElement;
    const st = normalize(raw)[which];
    root.setAttribute("data-textmode", st.mode);
    if (st.mode === "dark" || st.mode === "light") {
      const c = PRESET[st.mode];
      root.style.setProperty("--fg", c.fg);
      root.style.setProperty("--accent", c.accent);
      root.style.setProperty("--dim", c.dim);
    } else if (st.mode === "fixed") {
      root.style.setProperty("--fg", st.color);
      root.style.setProperty("--accent", st.color);
      root.style.setProperty("--dim", st.color);
    } else {
      // 炫彩：真实颜色由 CSS 的流动渐变决定，变量给浅色兜底
      root.style.setProperty("--fg", "#f8fafc");
      root.style.setProperty("--accent", "#f8fafc");
      root.style.setProperty("--dim", "#f8fafc");
    }
    // 常驻提示横幅的字体设置（任务栏 / 桌面共用同一份）
    const hint = normalize(raw).hint;
    // 任务栏横幅 14px 默认、桌面提示栏 20px 默认；两边都用同一个字体族/颜色。
    root.style.setProperty(
      "--hint-size",
      `${which === "taskbar" ? hint.taskbar_size : hint.size}px`,
    );
    root.style.setProperty("--hint-color", hint.color);
    const fam = hint.family.replace(/["\\<>;{}]/g, "").trim();
    root.style.setProperty(
      "--hint-family",
      fam
        ? `"${fam}", "Microsoft YaHei UI", "Segoe UI", sans-serif`
        : '"Segoe UI", "Microsoft YaHei UI", system-ui, sans-serif',
    );
  }

  return { MODES, defaults, normalize, apply };
})();
