// 计算 Chrome 扩展 ID（构建期一次性工具）。
//
// 扩展 ID 由打包密钥的公钥决定：SHA-256(SPKI DER) 的前 16 字节，
// 每个半字节映射到 a-p。所以密钥不变，ID 就不变 —— 注册表"外部安装"靠它定位。
const fs = require("fs");
const crypto = require("crypto");

const pem = fs.readFileSync("extension/cladm-ext.pem", "utf8");
const pub = crypto.createPublicKey(crypto.createPrivateKey(pem));
const der = pub.export({ type: "spki", format: "der" });
const hash = crypto.createHash("sha256").update(der).digest();

let id = "";
for (let i = 0; i < 16; i++) {
  id += String.fromCharCode(97 + (hash[i] >> 4));
  id += String.fromCharCode(97 + (hash[i] & 0x0f));
}

const manifest = JSON.parse(fs.readFileSync("extension/manifest.json", "utf8"));
if (id.length !== 32 || !/^[a-p]{32}$/.test(id)) {
  console.error("扩展 ID 计算结果不合法: " + id);
  process.exit(1);
}
console.log(JSON.stringify({ id, version: manifest.version, spki_bytes: der.length }));
