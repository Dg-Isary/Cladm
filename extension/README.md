# 浏览记录采集：两种分发方式

教师端的 HTTP 端点是 `http://<教师机IP>:<上报端口>/log`，两种方式共用同一个接口。

**端口不是固定的 5100**：教师端启动时会自己协商一个可用端口（避开被占用的），
并把实际地址显示在控制台底部。填地址时请照抄控制台里显示的那一条。

（早期版本写死 5100，那是历史行为，已经改掉了。）

## 方式一：MV3 扩展（推荐，功能最全）

目录：`extension/`

1. Chrome / Edge → `扩展程序` → 打开「开发者模式」→「加载已解压的扩展程序」→ 选这个目录。
2. 需要批量部署时，用组策略 `ExtensionInstallForcelist` 或 `ExtensionSettings` 把扩展及其 ID 强制安装。

能力：

| 项目 | 说明 |
|---|---|
| 主框架导航 | `webNavigation.onCommitted`，过滤 iframe 噪声 |
| SPA 路由 | `onHistoryStateUpdated`，抖音/B 站/网课切页不漏 |
| 标题 | 导航后追加一次 `tabs.get`；标题晚到时补发更正记录 |
| 去重 | 每条带稳定 `record_id`，重试不会写两条 |
| 重试 | 持久化队列 + `alarms` 兜底，断网/教师端没起也不丢 |
| 服务地址 | 存在 `chrome.storage`，改配置无需重新打包 |

**已知限制**：`referrer` 在 MV3 里拿不到（无内容脚本时没有 `document.referrer`），
所以扩展版该字段为空。需要来源信息的场合请用油猴版。

## 方式二：油猴脚本（分发最省事）

目录：`tampermonkey/cladm-logger.user.js`

1. 先装 Tampermonkey；
2. 打开脚本文件 → Tampermonkey 会提示安装；
3. 需要时把文件里 `SERVER` 改成你的教师机地址。

**为什么油猴版必须用 `GM_xmlhttpRequest`**：脚本跑在页面里，直接 `fetch` 到
`http://` 的教师端会被浏览器两重拦截 ——
https 页面请求 http 接口是**混合内容**，跨源还叠加 **CORS**。
`GM_xmlhttpRequest` 由 Tampermonkey 代发，才能绕过去。

### 两种方式怎么选

- 机房策略允许强制安装扩展 → 用**方式一**，能拿到标题与 SPA 路由，且不用学生配合。
- 只是临时抽查、或不想维护扩展 ID → 用**方式二**，一个文件发给学生装一次即可。
- **注意**：两种方式都依赖一个可被删除的组件（扩展 / Tampermonkey）。
  要防"学生把采集端卸掉"，真正的兜底是服务端直读浏览器 History 库 ——
  这部分尚未接入，属于后续工作。

## 接口约定

`POST /log`，`Content-Type: application/json`：

```json
{
  "ts_ms": 1796000000000,
  "url": "https://example.com/path?q=1",
  "title": "页面标题",
  "referrer": "https://from.example/",
  "browser": "chrome",
  "seat_id": "st01",
  "tab_id": 12,
  "record_id": "12-1a2b3c4d-1796000000000"
}
```

- `url` 必填；其余字段可缺省（兼容旧版只发 `{"url": "..."}` 的扩展）。
- `record_id` 相同的重复上报会被数据库唯一索引忽略，因此重试是幂等的。
- 成功返回 `200 {"ok":true}`。
