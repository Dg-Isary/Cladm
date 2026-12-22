# cladm 浏览记录采集

**扩展只和本机 cladm 服务说话，不直连教师端。装好就能用，不需要人填任何地址。**

```text
扩展 ──POST /cladm/browse──▶ 学生端服务 ──AgentMsg::Browse──▶ 教师端
       GET  /cladm/ext-config      （统一信道：spool + 重传 + 去重）
```

本机服务在 `127.0.0.1:5120~5129` 里挑一个端口，提供两个接口：

| 接口 | 用途 |
|---|---|
| `GET /cladm/ext-config` | 返回 `{"relay":"http://127.0.0.1:5120/cladm/browse","seat_id":"st01","enabled":true}` |
| `POST /cladm/browse` | 收一条浏览记录（JSON），返回 `{"ok":true}` |

只绑回环地址，局域网里别的机器碰不到。

## 为什么不让扩展直连教师端

* **数据不怕还原**：扩展自己的重试队列在 `chrome.storage`，而浏览器配置在 C 盘 ——
  还原会清掉它。交给服务后进 `spool.ndjson`（数据目录在 D 盘，不还原）。
* **机号不可伪造**：教师端从已认证的 TCP 连接取 `seat_id`，不信扩展自报的。
* **少一个对外端口**：教师端不再为扩展开 HTTP 端口，也就没有 CORS / 混合内容那套。

## 方式一：MV3 扩展（推荐，随学生端安装包装好）

`extension/` → 打包成 `extension/dist/cladm-ext.crx`。

**安装不需要人操作**：学生端安装包把 `.crx` 登记进注册表的"外部安装"键
（`HKLM\SOFTWARE\Google\Chrome\Extensions\<ID>` 与 Edge 对应的键，32 位浏览器读
`WOW6432Node`），Chrome/Edge 下次启动自动装上。扩展 ID 由打包密钥决定
（`dndlidhnhbjljgchkomhhojpfpgncgii`），所以**密钥不能换**。

能力：

| 项目 | 说明 |
|---|---|
| 主框架导航 | `webNavigation.onCommitted`，过滤 iframe 噪声 |
| SPA 路由 | `onHistoryStateUpdated`，抖音/B 站/网课切页不漏 |
| 标题 | 导航后追加一次 `tabs.get`；标题晚到时补发更正记录 |
| 去重 | 每条带稳定 `record_id`，教师端按它去重，重试不会写两条 |
| 重试 | 扩展侧仍有队列（服务没起时用）；服务起来后由 spool 负责重传 |
| 自动配置 | 轮询本机配置接口；4.2 起每 30 秒一次（`LOCAL_POLL_MINUTES=0.5`） |

**已知限制**：`referrer` 在 MV3 里拿不到（无内容脚本时没有 `document.referrer`），
该字段为空。需要来源信息的场合用油猴版。

## 方式二：油猴脚本（分发最省事）

`tampermonkey/cladm-logger.user.js`：装 Tampermonkey 后打开该文件即可。
同样走本机 relay，**不需要填地址**。

**为什么必须用 `GM_xmlhttpRequest`**：脚本跑在页面里，直接 `fetch` 到 `http://`
会被浏览器两重拦截 —— https 页面请求 http 接口是**混合内容**，跨源还叠加 **CORS**。
`GM_xmlhttpRequest` 由 Tampermonkey 代发才能绕过去（读本机配置接口也是同一个道理）。

### 两种方式怎么选

- 机房策略允许装扩展 → 用**方式一**（随安装包自动装好，能拿到标题与 SPA 路由）。
- 只是临时抽查、或不想维护扩展 → 用**方式二**，一个文件发给学生装一次。
- **防卸载（受管设备）**：MV3 版通过企业策略 `force_installed` 安装（学生点不了卸载 / 停用），学生端服务每 15 秒看守策略键：被删 / 被改会自动写回，同时给教师端记一条 Tamper 篡改事件。未受管设备上 Chrome 137+ / Edge 会停用自托管 `force_installed` 的非商店扩展，只能开发者模式手动加载（会有浏览器的开发者模式提示，无法官方关闭）。
- **扩展被停用/卸载的发现与惩罚**：学生端 `extguard` **直接读** Chrome/Edge 各配置的 `Secure Preferences` / `Preferences` 里的 `extensions.settings.<ID>.state` / `disable_reasons`，不是靠心跳判断（`GET /cladm/ext-config` 心跳只在配置里完全找不到本扩展时作兜底）。**是否惩罚 / 惩罚动作 / 警告秒数由教师端策略「策略 → 扩展守护」下发（`AgentConfig.ext_penalty`），默认不启用**；启用后可选「重启整机（默认）/ 重启浏览器 / 仅屏幕警告并记事件」，全屏警告倒计时内扩展恢复、策略关闭/改动或进入下课流程会取消，并给教师端记一条 Tamper。
- **注意**：油猴版（方式二）没有这层保护，依赖 Tampermonkey 本身；彻底兜底（服务端直读浏览器 History 库）尚未接入。

## 图标

`extension/icons/icon{16,32,48,128}.png`：蓝底白字 C + 右下绿点（上报中）。
manifest 的 `icons` 与 `action.default_icon` 都指向它们。
**不配图标时 Edge 的扩展管理页会显示一个黄色问号**（加载项列表里认不出这个扩展）——
4.1 起补上了图标；当前版本 4.2（配置轮询 30 秒）。

## 重新打包扩展

```powershell
# 一条命令：读 manifest.json / background.js / icons/*，用 cladm-ext.pem 签 CRX3，
# 写 extension/dist/cladm-ext.crx 和 extension/dist/cladm-ext.id（ID + 版本）
node extension\tools\pack-crx.js

# 确认 ID 没变（变了就要同步改注册表登记）；改扩展内容/图标后记得把 manifest.version +0.1
node extension\tools\compute-id.js
```

说明：`pack-crx.js` 不依赖 Chrome/Edge（自带 zip + CRX3 protobuf + RSA 签名）。
改版本号是必要的：浏览器按 `cladm-ext.id` 的第二行版本对比已装的旧版（4.1 → 4.2）才会自动更新；
`cladm-ext.pem` 保持不变，ID 才不变，注册表登记/企业策略才继续生效。

## 记录格式

`POST /cladm/browse`，`Content-Type: application/json`：

```json
{
  "ts_ms": 1796000000000,
  "url": "https://example.com/path?q=1",
  "title": "页面标题",
  "referrer": "https://from.example/",
  "browser": "chrome",
  "tab_id": 12,
  "record_id": "12-1a2b3c4d-1796000000000"
}
```

- `url` 必填且非空；其余字段可缺省，`ts_ms` 缺省时由服务补当前时间。
- **不要填 `seat_id`**：教师端从连接取，扩展自报的不作数。
- `record_id` 相同的重复记录会被教师端唯一索引忽略，因此重试是幂等的；
  留空也不会误去重（唯一索引把空值排除在外）。
- 成功返回 `200 {"ok":true}`；JSON 不合法或缺 `url` 返回 `400`。
