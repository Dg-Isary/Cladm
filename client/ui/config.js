// 学生端配置界面（手动双击时出现）。
//
// 后端命令：
//   cfg_state()                    -> { seatId, dataDir, configPath, teacherAddr, managed }
//   cfg_discover()                 -> [ "ip:port", ... ]
//   cfg_test(addr?)                -> 字符串结果
//   cfg_save(teacherAddr?)         -> 保存到 config.json
//   cfg_service()                  -> 服务安装/运行状态

const { core } = window.__TAURI__ ?? {};
const invoke = (cmd, args) => core.invoke(cmd, args ?? {});

const el = {
  seat: document.getElementById("seat"),
  dir: document.getElementById("dir"),
  cfgpath: document.getElementById("cfgpath"),
  addr: document.getElementById("addr"),
  out: document.getElementById("out"),
  svc: document.getElementById("svc"),
  discover: document.getElementById("btn-discover"),
  test: document.getElementById("btn-test"),
  save: document.getElementById("btn-save"),
};

function say(text, kind) {
  el.out.textContent = text;
  el.out.className = "out" + (kind ? " " + kind : "");
}

async function loadState() {
  try {
    const s = await invoke("cfg_state");
    el.seat.textContent = s.seatId || "—";
    el.dir.textContent = s.dataDir || "—";
    el.cfgpath.textContent = s.configPath || "—";
    el.addr.value = s.teacherAddr || "";
    if (!s.managed) {
      say("提示：当前是手动运行，保存后需要由服务生效。", "");
    }
  } catch (e) {
    say("读取配置失败: " + e, "bad");
  }
}

el.discover.addEventListener("click", async () => {
  el.discover.disabled = true;
  say("正在向本网段广播…");
  try {
    const found = await invoke("cfg_discover");
    if (!found || found.length === 0) {
      say("没有收到教师端应答。请确认教师端已启动，且在同一网段。", "bad");
    } else if (found.length === 1) {
      say("发现教师端: " + found[0] + "\n点击「保存」写入配置。", "ok");
      el.addr.value = found[0];
    } else {
      say(
        "发现多个应答（可能有机器在冒充教师端）:\n  " +
          found.join("\n  ") +
          "\n请人工确认后填一个。",
        "bad",
      );
    }
  } catch (e) {
    say("发现失败: " + e, "bad");
  } finally {
    el.discover.disabled = false;
  }
});

el.test.addEventListener("click", async () => {
  el.test.disabled = true;
  say("正在测试连接…");
  try {
    const r = await invoke("cfg_test", { addr: el.addr.value.trim() || null });
    say(r, "ok");
  } catch (e) {
    say("连接失败: " + e, "bad");
  } finally {
    el.test.disabled = false;
  }
});

el.save.addEventListener("click", async () => {
  try {
    const path = await invoke("cfg_save", { teacherAddr: el.addr.value.trim() || null });
    say("已保存到 " + path + "\n重启 cladm-studentd 服务后生效。", "ok");
  } catch (e) {
    say("保存失败: " + e, "bad");
  }
});

function say2(node, text, kind) {
  node.textContent = text;
  node.className = "out" + (kind ? " " + kind : "");
}

document.getElementById("btn-install").addEventListener("click", async () => {
  const out = document.getElementById("svcout");
  try {
    say2(out, await invoke("cfg_service_install"), "ok");
  } catch (e) {
    say2(out, "安装失败: " + e, "bad");
  }
});

document.getElementById("btn-start").addEventListener("click", async () => {
  const out = document.getElementById("svcout");
  try {
    say2(out, await invoke("cfg_service_start"), "ok");
  } catch (e) {
    say2(out, "启动失败: " + e, "bad");
  }
});

document.getElementById("btn-opendir").addEventListener("click", async () => {
  const out = document.getElementById("svcout");
  try {
    say2(out, "已打开 " + (await invoke("cfg_open_data_dir")), "ok");
  } catch (e) {
    say2(out, "打开失败: " + e, "bad");
  }
});

async function loadService() {
  try {
    el.svc.textContent = await invoke("cfg_service");
  } catch (e) {
    el.svc.textContent = "查询失败: " + e;
  }
}

loadState();
loadService();

// ---- 信息条外观（文字颜色模式） ----
const appEl = {
  tbMode: document.getElementById("app-tb-mode"),
  tbColor: document.getElementById("app-tb-color"),
  dsMode: document.getElementById("app-ds-mode"),
  dsColor: document.getElementById("app-ds-color"),
  out: document.getElementById("appearance-out"),
};

async function loadAppearance() {
  try {
    const s = await CLADM_APPEARANCE.load();
    appEl.tbMode.value = s.taskbar.mode;
    appEl.tbColor.value = s.taskbar.color;
    appEl.dsMode.value = s.desktop.mode;
    appEl.dsColor.value = s.desktop.color;
  } catch (e) {
    say2(appEl.out, "读取外观失败: " + e, "bad");
  }
}

document.getElementById("btn-appearance-save").addEventListener("click", async () => {
  try {
    const saved = await CLADM_APPEARANCE.save({
      taskbar: { mode: appEl.tbMode.value, color: appEl.tbColor.value },
      desktop: { mode: appEl.dsMode.value, color: appEl.dsColor.value },
    });
    say2(appEl.out, "已保存：" + JSON.stringify(saved), "ok");
  } catch (e) {
    say2(appEl.out, "保存失败: " + e, "bad");
  }
});

loadAppearance();
