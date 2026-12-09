# cladm 浏览记录采集

**装好就能上报，不需要人填任何地址。**

教师端的上报端口是**协商**出来的（避开被占用的端口），每台机器、每次启动都可能不同，
所以"让老师手填地址"这条路走不通。改成由学生端服务自动下发：

```
学生端服务  ──  127.0.0.1:5120~5129  GET /cladm/ext-config
                     │
                     ▼
        {"server":"http://<教师机>:<端口>/log","seat_id":"st01","enabled":true}
                     │
                     ▼
              浏览器扩展（MV3 / 油猴）自动开始上报
```

端点只绑回环地址，局域网里别的机器碰不到。

## 方式一：MV3 扩展（推荐，随学生端安装包装好）

`extension/` → 打包成 `extension/dist/cladm-ext.crx`。

**安装不需要人操作**：学生端安装包会把 `.crx` 登记进注册表的"外部安装"键
（`HKLM\SOFTWARE\Google\Chrome\Extensions\<ID>` 与 Edge 对应的键，32 位浏览器读
`WOW6432Node`），Chrome/Edge 下次启动自动装上。扩展 ID 由打包密钥决定
（`dndlidhnhbjljgchkomhhojpfpgncgii`），所以**密钥不能换**。

能力：

| 项目 | 说明 |
|---|---|
| 主框架导航 | `webNavigation.onCommitted`，过滤 iframe 噪声 |
| SPA 路由 | `onHistoryStateUpdated`，抖音/B 站/网课切页不漏 |
| 标题 | 导航后追加一次 `tabs.get`；标题晚到时补发更正记录 |
| 去重 | 每条带稳定 `record_id`，重试不会写两条 |
| 重试 | 持久化队列 + `alarms` 兜底，断网/教师端没起也不丢 |
| 自动配置 | 轮询本机配置端点；每分钟补一次，教师端换端口也能跟上 |
| 机号 | 由服务下发（比教师端按 IP 猜可靠） |

**已知限制**：`referrer` 在 MV3 里拿不到（无内容脚本时没有 `document.referrer`），
该字段为空。需要来源信息的场合用油猴版。

## 方式二：油猴脚本（分发最省事）

`tampermonkey/cladm-logger.user.js`：装 Tampermonkey 后打开该文件即可。

同样**自动取配置**（用 `GM_xmlhttpRequest` 读本机配置端点），
所以脚本里 `SERVER` 留空也能工作；服务没起来时才需要手填。

**为什么必须用 `GM_xmlhttpRequest`**：脚本跑在页面里，直接 `fetch` 到 `http://`
的教师端会被浏览器两重拦截 —— https 页面请求 http 接口是**混合内容**，
跨源还叠加 **CORS**。`GM_xmlhttpRequest` 由 Tampermonkey 代发才能绕过去
（读本机配置端点也是同一个道理）。

### 两种方式怎么选

- 机房策略允许装扩展 → 用**方式一**（随安装包自动装好，能拿到标题与 SPA 路由）。
- 只是临时抽查、或不想维护扩展 → 用**方式二**，一个文件发给学生装一次。
- **注意**：两种方式都依赖一个可被删除的组件（扩展 / Tampermonkey）。
  要防"学生把采集端卸掉"，真正的兜底是服务端直读浏览器 History 库 —— 尚未接入。

## 重新打包扩展

```powershell
# 1) 干净目录里只放扩展本体
New-Item -ItemType Directory -Force target\ext-stage | Out-Null
Copy-Item extension\manifest.json,extension\background.js target\ext-stage\

# 2) Chrome 打包（密钥固定 → ID 不变）
& "C:\Program Files\Google\Chrome\Application\chrome.exe" `
  --pack-extension=target\ext-stage --pack-extension-key=extension\cladm-ext.pem
Copy-Item target\ext-stage.crx extension\dist\cladm-ext.crx

# 3) 确认 ID 没变（变了就要同步改注册表登记）
node extension\tools\compute-id.js
```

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
