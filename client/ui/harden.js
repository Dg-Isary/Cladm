// 课堂环境加固：禁掉 WebView2 自带的浏览器行为。
//
// 这些窗口是给学生用的，浏览器默认右键菜单（刷新、检查元素、打印…）
// 既没有用途，又容易被当成"折腾"的入口。快捷键同理。
//
// 说明：这不是安全边界，只是把明显的入口关掉；真正的防护在服务端。

(() => {
  "use strict";

  // 右键菜单
  document.addEventListener("contextmenu", (e) => e.preventDefault(), {
    capture: true,
  });

  // 拖拽选中 / 拖拽图片（避免误拖出一个孤儿窗口）
  document.addEventListener("selectstart", (e) => e.preventDefault());
  document.addEventListener("dragstart", (e) => e.preventDefault());

  // 常用快捷键：刷新、打印、查看源码、开发者工具
  const blockedCtrl = new Set(["r", "p", "u", "s"]);
  const blockedCtrlShift = new Set(["i", "j", "c", "r"]);
  window.addEventListener(
    "keydown",
    (e) => {
      const k = (e.key || "").toLowerCase();
      if (k === "f12" || k === "f5") {
        e.preventDefault();
        return;
      }
      if (e.ctrlKey || e.metaKey) {
        if (e.shiftKey && blockedCtrlShift.has(k)) {
          e.preventDefault();
          return;
        }
        if (blockedCtrl.has(k)) {
          e.preventDefault();
        }
      }
    },
    { capture: true },
  );
})();
