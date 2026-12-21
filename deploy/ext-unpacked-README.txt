cladm 浏览记录扩展 —— 开发者模式手动加载（兜底方案）
========================================================

适用：这台电脑没有加入 AD 域、也没做 Chrome Enterprise Core 云注册时，
Chrome 137+ / Edge 新版会禁用或拒绝“不在应用商店”的扩展
（提示“该扩展程序未列在 Chrome 应用商店中，并可能是在您不知情的情况下添加的”）。
这时用“加载已解压的扩展程序”手动装，每台机器做一次即可。

【Chrome】
  1. 地址栏输入  chrome://extensions  回车。
  2. 如果列表里有“cladm 浏览记录上报”（提示未列在商店、开关灰掉的外部安装版），
     先点它的“移除”。同 ID 不能并存；未受管时后台服务不会再把它自动装回来。
  3. 右上角打开“开发者模式”。
  4. 点左上角“加载已解压的扩展程序”，选择本文件所在目录：
         C:\Program Files\cladm\ext-unpacked
     → 列表里出现“cladm 浏览记录上报 4.1”，确认开关是打开的。
  5. 重启 Chrome。如果启动时弹出“停用开发者模式运行的扩展程序”，点“取消”（保留）。

【Microsoft Edge】
  1. 地址栏输入  edge://extensions  回车。
  2. 若有被禁用的外部安装版，先“删除”。
  3. 左下角打开“开发人员模式”。
  4. 点“加载解压缩的扩展”，同样选择 C:\Program Files\cladm\ext-unpacked。

说明
  - 目录里 manifest.json 带 "key"（和 cladm-ext.crx 同一把公钥），
    扩展 ID 仍是 dndlidhnhbjljgchkomhhojpfpgncgii，教师端/服务端无需改动。
  - 手动加载后扩展会一直保留（跟着这个浏览器配置文件）。
  - 更正规的方式是让设备“受管”（AD 入域 / Chrome Enterprise Core），
    见安装目录 enterprise\ 下的检查脚本与仓库 docs\enterprise-management.md。
