// CRX3 打包工具（不依赖 Chrome / Edge 可执行文件）：
//
//   node extension/tools/pack-crx.js
//
// 读取 extension/{manifest.json, background.js, icons/*.png}，用
// extension/cladm-ext.pem（打包密钥，必须保留：扩展 ID 由它的公钥决定）
// 签出 CRX3，写出：
//   extension/dist/cladm-ext.crx   —— 策略 update_url 指到的下载本体
//   extension/dist/cladm-ext.id    —— 两行 sidecar：ID + 版本（服务端 update.xml 用）
//
// CRX3 结构： "Cr24" | u32le(3) | u32le(header_len) | CrxFileHeader | zip
//   CrxFileHeader { repeated AsymmetricKeyProof sha256_with_rsa = 2;
//                   bytes signed_header_data = 10000 }
//   AsymmetricKeyProof { bytes public_key = 1; bytes signature = 2 }
//   SignedData { bytes crx_id = 1 }（= sha256(公钥 SPKI DER) 的前 16 字节）
//   签名内容 = "CRX3 SignedData\0" + u32le(SignedData 长度) + SignedData + zip 全部字节

const fs = require("fs");
const path = require("path");
const zlib = require("zlib");
const crypto = require("crypto");

const ROOT = path.resolve(__dirname, "..");
const OUT_DIR = path.join(ROOT, "dist");
const PEM = path.join(ROOT, "cladm-ext.pem");

function u16(n) {
  const b = Buffer.alloc(2);
  b.writeUInt16LE(n >>> 0, 0);
  return b;
}
function u32(n) {
  const b = Buffer.alloc(4);
  b.writeUInt32LE(n >>> 0, 0);
  return b;
}

// ---- CRC32（zip 用） ----
const CRC_TABLE = (() => {
  const t = new Uint32Array(256);
  for (let n = 0; n < 256; n++) {
    let c = n;
    for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
    t[n] = c >>> 0;
  }
  return t;
})();
function crc32(buf) {
  let c = 0xffffffff;
  for (let i = 0; i < buf.length; i++) c = CRC_TABLE[(c ^ buf[i]) & 0xff] ^ (c >>> 8);
  return (c ^ 0xffffffff) >>> 0;
}

// ---- 最小 zip 打包（只用 deflate，足够 Chrome/Edge 读取 CRX 里的 zip） ----
function buildZip(entries) {
  const locals = [];
  const centrals = [];
  let offset = 0;
  for (const { name, data } of entries) {
    const nameBuf = Buffer.from(name, "utf8");
    const comp = zlib.deflateRawSync(data, { level: 9 });
    const crc = crc32(data);
    const dosDate = 0x21; // 1980-01-01（固定时间戳，产物可复现）
    const dosTime = 0;
    const local = Buffer.concat([
      u32(0x04034b50),
      u16(20), // version needed
      u16(0x0800), // UTF-8 文件名
      u16(8), // deflate
      u16(dosTime),
      u16(dosDate),
      u32(crc),
      u32(comp.length),
      u32(data.length),
      u16(nameBuf.length),
      u16(0),
      nameBuf,
    ]);
    locals.push(local, comp);
    const central = Buffer.concat([
      u32(0x02014b50),
      u16(20), // version made by
      u16(20), // version needed
      u16(0x0800),
      u16(8),
      u16(dosTime),
      u16(dosDate),
      u32(crc),
      u32(comp.length),
      u32(data.length),
      u16(nameBuf.length),
      u16(0), // extra len
      u16(0), // comment len
      u16(0), // disk
      u16(0), // internal attrs
      u32(0), // external attrs
      u32(offset),
      nameBuf,
    ]);
    centrals.push(central);
    offset += local.length + comp.length;
  }
  const cd = Buffer.concat(centrals);
  const eocd = Buffer.concat([
    u32(0x06054b50),
    u16(0),
    u16(0),
    u16(entries.length),
    u16(entries.length),
    u32(cd.length),
    u32(offset),
    u16(0),
  ]);
  return Buffer.concat([...locals, cd, eocd]);
}

// ---- 极简 protobuf 编码 ----
function varint(n) {
  const out = [];
  let v = n;
  while (v >= 0x80) {
    out.push((v & 0x7f) | 0x80);
    v = Math.floor(v / 128);
  }
  out.push(v);
  return Buffer.from(out);
}
function lenDelim(field, buf) {
  return Buffer.concat([varint(field * 8 + 2), varint(buf.length), buf]);
}
function crxIdOf(spkiDer) {
  const h = crypto.createHash("sha256").update(spkiDer).digest();
  let id = "";
  for (let i = 0; i < 16; i++) {
    id += String.fromCharCode(97 + (h[i] >> 4));
    id += String.fromCharCode(97 + (h[i] & 0x0f));
  }
  return { id, raw: h.subarray(0, 16) };
}

function main() {
  const manifest = JSON.parse(fs.readFileSync(path.join(ROOT, "manifest.json"), "utf8"));
  const entries = [
    { name: "manifest.json", data: fs.readFileSync(path.join(ROOT, "manifest.json")) },
    { name: "background.js", data: fs.readFileSync(path.join(ROOT, "background.js")) },
  ];
  if (manifest.icons && typeof manifest.icons === "object") {
    for (const key of Object.keys(manifest.icons).sort((a, b) => Number(a) - Number(b))) {
      const rel = String(manifest.icons[key]).replace(/^\/+/, "");
      if (!/^icons\/[A-Za-z0-9._-]+\.png$/.test(rel)) {
        throw new Error(`manifest.icons 路径不认识: ${rel}`);
      }
      entries.push({ name: rel, data: fs.readFileSync(path.join(ROOT, rel)) });
    }
  }
  const zip = buildZip(entries);

  const priv = crypto.createPrivateKey(fs.readFileSync(PEM, "utf8"));
  const pubDer = crypto.createPublicKey(priv).export({ type: "spki", format: "der" });
  const { id, raw } = crxIdOf(pubDer);

  const signedData = lenDelim(1, raw);
  const prefix = Buffer.concat([
    Buffer.from("CRX3 SignedData", "ascii"),
    Buffer.from([0]),
    u32(signedData.length),
  ]);
  const signature = crypto.sign("RSA-SHA256", Buffer.concat([prefix, signedData, zip]), priv);
  const proof = Buffer.concat([lenDelim(1, pubDer), lenDelim(2, signature)]);
  const header = Buffer.concat([lenDelim(2, proof), lenDelim(10000, signedData)]);
  const crx = Buffer.concat([
    Buffer.from("Cr24", "ascii"),
    u32(3),
    u32(header.length),
    header,
    zip,
  ]);

  fs.mkdirSync(OUT_DIR, { recursive: true });
  fs.writeFileSync(path.join(OUT_DIR, "cladm-ext.crx"), crx);
  fs.writeFileSync(path.join(OUT_DIR, "cladm-ext.id"), `${id}\r\n${manifest.version}\r\n`);

  console.log(
    JSON.stringify({
      id,
      version: manifest.version,
      files: entries.map((e) => e.name),
      crx_bytes: crx.length,
      zip_bytes: zip.length,
    }),
  );
}

main();
