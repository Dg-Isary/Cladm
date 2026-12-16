// 信息条外观：文字颜色模式。
//
// 设置持久化在 <数据目录>/appearance.json，由 Rust 侧 appearance_get /
// appearance_set 两个命令读写；保存后 Rust 会广播 appearance-changed 事件，
// 任务栏条、桌面信息条收到事件后立即重绘。
//
// 模式：dark(深色) / light(浅色) / fixed(固定颜色) / rainbow(炫彩)
// 任务栏条与桌面信息条各自独立保存。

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
  }

  async function load() {
    try {
      const raw = await window.__TAURI__?.core?.invoke("appearance_get");
      return normalize(raw);
    } catch (e) {
      console.error("读取外观设置失败", e);
      return defaults();
    }
  }

  async function save(settings) {
    const data = normalize(settings);
    await window.__TAURI__?.core?.invoke("appearance_set", { value: data });
    return data;
  }

  return { MODES, defaults, normalize, apply, load, save };
})();
