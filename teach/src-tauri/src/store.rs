//! 教师端持久化：事件、浏览记录、座位档案、点名占用。
//!
//! 用 `rusqlite`（bundled SQLite）：教师端是"随便查"的读路径，需要按座位/时间/
//! 类别过滤、域名聚合、导出，索引的价值远大于文件式存储。
//!
//! 并发约定：`Connection` 不是 `Sync`，这里用一个 `Mutex` 包住，
//! 一次只让一个线程用同一条连接。教师端这点并发量完全够用。

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use cladm_proto::{BrowseRecord, Event, SeatInfo};
use rusqlite::{params, Connection, OptionalExtension};

/// 保留天数。教师端留得比学生端久（学生端只当缓冲）。
const RETENTION_DAYS: i64 = 90;

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 便捷：把 `Duration` 换算成"多少毫秒前"的时间戳。
pub fn ago(d: Duration) -> i64 {
    now_ms() - d.as_millis() as i64
}

pub fn retention_days() -> i64 {
    RETENTION_DAYS
}

/// `browse` 表里供 IDF 聚合用的原始一行（`title` / `referrer` 空值已归一为空串）。
#[derive(Clone, Debug)]
pub struct BrowseRow {
    pub ts: i64,
    pub seat: String,
    pub host: String,
    pub url: String,
    pub title: String,
    pub referrer: String,
}

pub struct Store {
    db: Mutex<Connection>,
    /// 数据目录（保留给"打开数据目录/导出到根下"的界面功能）。
    #[allow(dead_code)]
    root: PathBuf,
}

/// 事件等级（教师端「事件」页分级筛选用）：
///
/// * `high`   —— 告警：数据库 `alert = 1`（断网/断网重启/教师失联/极域篡改·杀手/
///                键盘疑似故障/篡改/拔键鼠/游戏策略被还原等）
/// * `medium` —— 异常（非告警）：`net` / `eclass` / `forge` / `keyboard` / `game` /
///                `input` / `tamper` 类别里的普通事件（网络恢复、极域重启、可疑信号、卡键等）
/// * `low`    —— 常规信息：点名、下课、生命周期、自检等
pub fn event_level(category: &str, alert: bool) -> &'static str {
    if alert {
        "high"
    } else if matches!(
        category,
        "net" | "eclass" | "forge" | "keyboard" | "game" | "input" | "tamper" | "script" | "netcfg"
    ) {
        "medium"
    } else {
        "low"
    }
}

/// AdGuard Home DNS 查询审计的一行（来自 `dns_queries` 表）。
#[derive(Clone, Debug)]
pub struct DnsRow {
    pub ts: i64,
    pub client: String,
    pub domain: String,
    /// 查询类型（A/AAAA/CNAME…）：明细表直接查 dns_queries；排行聚合只用到上面三个字段。
    #[allow(dead_code)]
    pub qtype: String,
}

impl Store {
    pub fn open(root: &Path) -> Result<Self> {
        std::fs::create_dir_all(root)?;
        let db_path = root.join("teach.db");
        let conn = Connection::open(&db_path)
            .with_context(|| format!("打开教师端数据库失败: {}", db_path.display()))?;

        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.busy_timeout(Duration::from_secs(5))?;

        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS events (
                id       INTEGER PRIMARY KEY AUTOINCREMENT,
                ts       INTEGER NOT NULL,
                seat     TEXT    NOT NULL,
                category TEXT    NOT NULL,
                kind     TEXT    NOT NULL,
                summary  TEXT    NOT NULL,
                alert    INTEGER NOT NULL,
                raw      TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_events_ts   ON events(ts);
            CREATE INDEX IF NOT EXISTS idx_events_seat ON events(seat, ts);
            CREATE INDEX IF NOT EXISTS idx_events_cat  ON events(category, ts);

            CREATE TABLE IF NOT EXISTS browse (
                id        INTEGER PRIMARY KEY AUTOINCREMENT,
                ts        INTEGER NOT NULL,
                seat      TEXT    NOT NULL,
                host      TEXT    NOT NULL,
                url       TEXT    NOT NULL,
                title     TEXT,
                referrer  TEXT,
                browser   TEXT,
                record_id TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_browse_ts   ON browse(ts);
            CREATE INDEX IF NOT EXISTS idx_browse_seat ON browse(seat, ts);
            CREATE INDEX IF NOT EXISTS idx_browse_host ON browse(host, ts);
            CREATE UNIQUE INDEX IF NOT EXISTS idx_browse_rid
                ON browse(record_id) WHERE record_id IS NOT NULL AND record_id <> '';
            -- 浏览排行「降权」权重：老师每点一次某形态的降权按钮，clicks+1（综合分 −0.5/次）。
            CREATE TABLE IF NOT EXISTS browse_weights (
                shape      TEXT    PRIMARY KEY,
                clicks     INTEGER NOT NULL DEFAULT 0,
                updated_ts INTEGER NOT NULL DEFAULT 0
            );
            -- 降权修改的撤销栈（LIFO）：每点一次降权记一条 prev_clicks；「撤销权重修改」弹出最近一条并恢复原点击数。
            CREATE TABLE IF NOT EXISTS browse_weight_history (
                id          INTEGER PRIMARY KEY AUTOINCREMENT,
                shape       TEXT    NOT NULL,
                prev_clicks INTEGER NOT NULL DEFAULT 0,
                ts          INTEGER NOT NULL DEFAULT 0
            );
            -- AdGuard Home DNS 查询审计：从 /control/querylog 拉取的查询日志（uid 去重）。
            CREATE TABLE IF NOT EXISTS dns_queries (
                id      INTEGER PRIMARY KEY AUTOINCREMENT,
                uid     TEXT    NOT NULL UNIQUE,
                ts      INTEGER NOT NULL,
                client  TEXT    NOT NULL,
                domain  TEXT    NOT NULL,
                qtype   TEXT    NOT NULL DEFAULT ''
            );
            CREATE INDEX IF NOT EXISTS idx_dns_ts ON dns_queries(ts);
            CREATE INDEX IF NOT EXISTS idx_dns_domain ON dns_queries(domain);

            CREATE TABLE IF NOT EXISTS seats (
                seat       TEXT PRIMARY KEY,
                hostname   TEXT,
                ip         TEXT,
                mac        TEXT,
                os         TEXT,
                first_seen INTEGER,
                last_seen  INTEGER
            );

            -- 点名占用：同一场次里一个名字只能被一台机器占住。
            CREATE TABLE IF NOT EXISTS roll_claims (
                session_id INTEGER NOT NULL,
                name       TEXT    NOT NULL,
                seat       TEXT    NOT NULL,
                ts         INTEGER NOT NULL,
                PRIMARY KEY (session_id, name)
            );
            CREATE INDEX IF NOT EXISTS idx_claims_seat ON roll_claims(session_id, seat);

            -- 点名场次：用来判断哪一次上机是当前生效的。
            CREATE TABLE IF NOT EXISTS roll_sessions (
                session_id INTEGER PRIMARY KEY,
                started_ts INTEGER NOT NULL
            );

            -- 一场点名的应到名单（姓名 + 班级）。签到结果在 roll_claims 里，
            -- 「未签到」= 这里有的名字 roll_claims 里没有。
            CREATE TABLE IF NOT EXISTS roll_roster (
                session_id INTEGER NOT NULL,
                name       TEXT    NOT NULL,
                class_name TEXT    NOT NULL DEFAULT '',
                PRIMARY KEY (session_id, name)
            );

            -- 学生选中了名字、等老师确认（一轮里每个座位只留最新的一条）。
            CREATE TABLE IF NOT EXISTS roll_pending (
                session_id INTEGER NOT NULL,
                seat       TEXT    NOT NULL,
                name       TEXT    NOT NULL,
                ts         INTEGER NOT NULL,
                PRIMARY KEY (session_id, seat)
            );",
        )?;

        let store = Self {
            db: Mutex::new(conn),
            root: root.to_path_buf(),
        };
        store.prune().ok();
        Ok(store)
    }

    #[allow(dead_code)]
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.db.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// 记录一条事件。
    pub fn insert_event(&self, seat_id: &str, ev: &Event) -> Result<()> {
        let kind = serde_json::to_value(ev)
            .ok()
            .and_then(|v| v.get("type").and_then(|t| t.as_str()).map(String::from))
            .unwrap_or_else(|| "unknown".to_string());
        let raw = serde_json::to_string(ev).unwrap_or_default();
        let conn = self.lock();
        conn.execute(
            "INSERT INTO events (ts, seat, category, kind, summary, alert, raw)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                now_ms(),
                seat_id,
                ev.category(),
                kind,
                ev.summary(),
                if ev.is_alert() { 1 } else { 0 },
                raw
            ],
        )?;
        Ok(())
    }

    /// 记录一条浏览记录；`record_id` 重复时静默忽略（扩展重传/更正）。
    pub fn insert_browse(&self, rec: &BrowseRecord, seat_fallback: &str) -> Result<()> {
        let seat = if rec.seat_id.trim().is_empty() {
            seat_fallback.to_string()
        } else {
            rec.seat_id.clone()
        };
        let ts = if rec.ts_ms > 0 { rec.ts_ms } else { now_ms() };
        let conn = self.lock();
        conn.execute(
            "INSERT OR IGNORE INTO browse
             (ts, seat, host, url, title, referrer, browser, record_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                ts,
                seat,
                rec.host(),
                rec.url,
                rec.title,
                rec.referrer,
                rec.browser,
                rec.record_id
            ],
        )?;
        Ok(())
    }

    /// 更新座位档案（首次见到即建档）。
    pub fn upsert_seat(&self, seat: &SeatInfo) -> Result<()> {
        let now = now_ms();
        let conn = self.lock();
        conn.execute(
            "INSERT INTO seats (seat, hostname, ip, mac, os, first_seen, last_seen)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)
             ON CONFLICT(seat) DO UPDATE SET
               hostname=excluded.hostname, ip=excluded.ip, mac=excluded.mac,
               os=excluded.os, last_seen=excluded.last_seen",
            params![
                seat.seat_id,
                seat.hostname,
                seat.ip,
                seat.mac,
                seat.os,
                now
            ],
        )?;
        Ok(())
    }

    /// 原始统计（不经过任何时间过滤）—— 排障用。
    ///
    /// 专门用来区分"库里没数据"和"被时间窗口过滤掉了"：
    /// `eventsTotal` 是表里真实条数，`eventsInWindow` 是 24 小时内的条数。
    pub fn raw_stats(&self) -> Result<serde_json::Value> {
        let conn = self.lock();
        let one = |sql: &str| -> i64 { conn.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap_or(0) };
        let opt = |sql: &str| -> Option<i64> {
            conn.query_row(sql, [], |r| r.get::<_, Option<i64>>(0))
                .unwrap_or(None)
        };
        let cutoff = now_ms() - RETENTION_DAYS * 86_400_000;
        let _ = cutoff;
        let from24 = now_ms() - 86_400_000;
        Ok(serde_json::json!({
            "events": one("SELECT COUNT(*) FROM events"),
            "eventsMinTs": opt("SELECT MIN(ts) FROM events"),
            "eventsMaxTs": opt("SELECT MAX(ts) FROM events"),
            "eventsInWindow": conn
                .query_row("SELECT COUNT(*) FROM events WHERE ts >= ?1", [from24], |r| {
                    r.get::<_, i64>(0)
                })
                .unwrap_or(0),
            "browse": one("SELECT COUNT(*) FROM browse"),
            "seats": one("SELECT COUNT(*) FROM seats"),
        }))
    }

    /// 已知座位档案（**含已离线的**），用于在看板里显示离线机器。
    pub fn known_seats(&self) -> Result<Vec<serde_json::Value>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT seat, hostname, ip, mac, os, first_seen, last_seen
             FROM seats ORDER BY seat",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(serde_json::json!({
                "seatId": r.get::<_, String>(0)?,
                "hostname": r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                "ip": r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                "mac": r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                "os": r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                "firstSeen": r.get::<_, i64>(5)?,
                "lastSeen": r.get::<_, i64>(6)?,
            }))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// 从档案里删掉一台机器（离线机器不再显示）。返回删了几行。
    pub fn forget_seat(&self, seat_id: &str) -> Result<usize> {
        let conn = self.lock();
        Ok(conn.execute("DELETE FROM seats WHERE seat=?1", params![seat_id])?)
    }

    /// 查询事件。空字符串表示不过滤。
    /// 查事件。`level` 分级筛选：`high` 告警 / `medium` 异常（非告警）/ `low` 常规；None/空 = 全部。
    pub fn query_events(
        &self,
        seat: Option<&str>,
        category: Option<&str>,
        level: Option<&str>,
        from_ms: i64,
        limit: i64,
    ) -> Result<Vec<serde_json::Value>> {
        let conn = self.lock();
        let level = level.unwrap_or("").trim();
        let mut stmt = conn.prepare(
            "SELECT id, ts, seat, category, kind, summary, alert FROM events
             WHERE ts >= ?1
               AND (?2 = '' OR seat = ?2)
               AND (?3 = '' OR category = ?3)
               AND (?4 = ''
                    OR (?4 = 'high' AND alert != 0)
                    OR (?4 = 'medium' AND alert = 0 AND category IN
                         ('forge','eclass','keyboard','game','input','tamper','net','script','netcfg'))
                    OR (?4 = 'low' AND alert = 0 AND category NOT IN
                         ('forge','eclass','keyboard','game','input','tamper','net','script','netcfg')))
             ORDER BY ts DESC, id DESC LIMIT ?5",
        )?;
        let rows = stmt.query_map(
            params![
                from_ms,
                seat.unwrap_or(""),
                category.unwrap_or(""),
                level,
                limit.clamp(1, 5_000)
            ],
            |r| {
                let category: String = r.get(3)?;
                let alert = r.get::<_, i64>(6)? != 0;
                Ok(serde_json::json!({
                    "id": r.get::<_, i64>(0)?,
                    "ts": r.get::<_, i64>(1)?,
                    "seat": r.get::<_, String>(2)?,
                    "category": category,
                    "kind": r.get::<_, String>(4)?,
                    "summary": r.get::<_, String>(5)?,
                    "alert": alert,
                    "level": event_level(&category, alert),
                }))
            },
        )?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// 查询浏览记录（单 host 兼容入口：内部转给 `query_browse_hosts`）。
    /// 保留旧签名给既有调用/测试；新代码可直接用 `query_browse_hosts`。
    #[allow(dead_code)]
    pub fn query_browse(
        &self,
        seat: Option<&str>,
        host: Option<&str>,
        keyword: Option<&str>,
        from_ms: i64,
        limit: i64,
    ) -> Result<Vec<serde_json::Value>> {
        match host.map(str::trim).filter(|h| !h.is_empty()) {
            Some(h) => self.query_browse_hosts(seat, &[h.to_string()], keyword, from_ms, limit),
            None => self.query_browse_hosts(seat, &[], keyword, from_ms, limit),
        }
    }

    /// 查询浏览记录，支持**多个域名 OR 匹配**（排行页多选域名联动筛选用）。
    ///
    /// `hosts` 为空 = 不按域名过滤（等价旧 `host = None`）；重复/空白项会被忽略。
    pub fn query_browse_hosts(
        &self,
        seat: Option<&str>,
        hosts: &[String],
        keyword: Option<&str>,
        from_ms: i64,
        limit: i64,
    ) -> Result<Vec<serde_json::Value>> {
        let mut hosts: Vec<String> = hosts
            .iter()
            .map(|h| h.trim().to_string())
            .filter(|h| !h.is_empty())
            .collect();
        hosts.sort();
        hosts.dedup();

        let conn = self.lock();
        let mut sql = String::from(
            "SELECT ts, seat, host, url, title, browser FROM browse
             WHERE ts >= ?1
               AND (?2 = '' OR seat = ?2)
               AND (?3 = '' OR url LIKE '%' || ?3 || '%'
                            OR IFNULL(title,'') LIKE '%' || ?3 || '%')",
        );
        let mut args: Vec<rusqlite::types::Value> = vec![
            rusqlite::types::Value::Integer(from_ms),
            rusqlite::types::Value::Text(seat.unwrap_or("").to_string()),
            rusqlite::types::Value::Text(keyword.unwrap_or("").to_string()),
        ];
        if !hosts.is_empty() {
            sql.push_str(" AND host IN (");
            for i in 0..hosts.len() {
                if i > 0 {
                    sql.push(',');
                }
                sql.push('?');
            }
            sql.push(')');
            for h in &hosts {
                args.push(rusqlite::types::Value::Text(h.clone()));
            }
        }
        sql.push_str(" ORDER BY ts DESC, id DESC LIMIT ?");
        args.push(rusqlite::types::Value::Integer(limit.clamp(1, 5_000)));

        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(args.iter()), |r| {
            Ok(serde_json::json!({
                "ts": r.get::<_, i64>(0)?,
                "seat": r.get::<_, String>(1)?,
                "host": r.get::<_, String>(2)?,
                "url": r.get::<_, String>(3)?,
                "title": r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                "browser": r.get::<_, Option<String>>(5)?.unwrap_or_default(),
            }))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// 域名访问排行 —— 老师"倒查"时最有用的视图。
    pub fn top_hosts(&self, since_ms: i64, limit: i64) -> Result<Vec<serde_json::Value>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT host, COUNT(*) AS n, COUNT(DISTINCT seat) AS seats
             FROM browse WHERE ts >= ?1 GROUP BY host ORDER BY n DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![since_ms, limit.clamp(1, 200)], |r| {
            Ok(serde_json::json!({
                "host": r.get::<_, String>(0)?,
                "visits": r.get::<_, i64>(1)?,
                "seats": r.get::<_, i64>(2)?,
            }))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// 分批（按 id 游标）流式读取 `ts >= from_ms` 的浏览记录，供 IDF 排行聚合。
    ///
    /// 不把全表一次读进内存：每批最多 `chunk` 条，交给回调累加；
    /// 游标是 `id > after_id`（不是 OFFSET），深翻也不退化。
    pub fn each_browse_since<F: FnMut(BrowseRow)>(
        &self,
        from_ms: i64,
        chunk: usize,
        mut f: F,
    ) -> Result<usize> {
        let chunk = chunk.clamp(1, 5_000) as i64;
        let conn = self.lock();
        let mut after_id: i64 = 0;
        let mut total = 0usize;
        loop {
            let (batch, last_id) = {
                let mut stmt = conn.prepare(
                    "SELECT id, ts, seat, host, url, IFNULL(title,''), IFNULL(referrer,'')
                     FROM browse WHERE ts >= ?1 AND id > ?2 ORDER BY id LIMIT ?3",
                )?;
                let rows = stmt.query_map(params![from_ms, after_id, chunk], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        BrowseRow {
                            ts: r.get::<_, i64>(1)?,
                            seat: r.get::<_, String>(2)?,
                            host: r.get::<_, String>(3)?,
                            url: r.get::<_, String>(4)?,
                            title: r.get::<_, String>(5)?,
                            referrer: r.get::<_, String>(6)?,
                        },
                    ))
                })?;
                let mut batch = Vec::new();
                let mut last_id = after_id;
                for row in rows {
                    let (id, br) = row?;
                    last_id = id;
                    batch.push(br);
                }
                (batch, last_id)
            };
            let n = batch.len();
            total += n;
            for br in batch {
                f(br);
            }
            if n < chunk as usize || last_id <= after_id {
                break;
            }
            after_id = last_id;
        }
        Ok(total)
    }

    /// 概览统计。
    pub fn stats(&self) -> Result<serde_json::Value> {
        let conn = self.lock();
        let one = |sql: &str, since: Option<i64>| -> i64 {
            let r = match since {
                Some(s) => conn.query_row(sql, params![s], |r| r.get::<_, i64>(0)),
                None => conn.query_row(sql, [], |r| r.get::<_, i64>(0)),
            };
            r.unwrap_or(0)
        };
        Ok(serde_json::json!({
            "events": one("SELECT COUNT(*) FROM events", None),
            "browse": one("SELECT COUNT(*) FROM browse", None),
            "seats": one("SELECT COUNT(*) FROM seats", None),
            "alerts24h": one("SELECT COUNT(*) FROM events WHERE alert=1 AND ts >= ?1",
                             Some(now_ms() - 86_400_000)),
        }))
    }

    /// 导出事件为 CSV 文本。
    #[allow(dead_code)] // 旧入口（兼容 / 单测）；界面导出走 export_events_csv_filtered
    pub fn export_events_csv(&self, from_ms: i64) -> Result<String> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT ts, seat, category, kind, summary FROM events WHERE ts >= ?1 ORDER BY ts",
        )?;
        let rows = stmt.query_map(params![from_ms], |r| {
            Ok(vec![
                fmt_ts(r.get::<_, i64>(0)?),
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ])
        })?;
        let rows: Vec<Vec<String>> = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(to_csv(&["时间", "座位", "大类", "事件", "摘要"], &rows))
    }

    /// 导出事件为 CSV，跟随界面当前筛选：座位 / 类别 / 等级（high/medium/low，空=全部）。
    /// 多一列「等级」方便老师对照；筛选语义与 `query_events` 完全一致。
    pub fn export_events_csv_filtered(
        &self,
        from_ms: i64,
        seat: Option<&str>,
        category: Option<&str>,
        level: Option<&str>,
    ) -> Result<String> {
        let conn = self.lock();
        let level = level.unwrap_or("").trim();
        let mut stmt = conn.prepare(
            "SELECT ts, seat, category, kind, summary, alert FROM events
             WHERE ts >= ?1
               AND (?2 = '' OR seat = ?2)
               AND (?3 = '' OR category = ?3)
               AND (?4 = ''
                    OR (?4 = 'high' AND alert != 0)
                    OR (?4 = 'medium' AND alert = 0 AND category IN
                         ('forge','eclass','keyboard','game','input','tamper','net'))
                    OR (?4 = 'low' AND alert = 0 AND category NOT IN
                         ('forge','eclass','keyboard','game','input','tamper','net')))
             ORDER BY ts",
        )?;
        let rows = stmt.query_map(
            params![from_ms, seat.unwrap_or(""), category.unwrap_or(""), level],
            |r| {
                let category: String = r.get(2)?;
                let alert = r.get::<_, i64>(5)? != 0;
                let lv = event_level(&category, alert);
                let lv_text = match lv {
                    "high" => "告警",
                    "medium" => "异常",
                    _ => "常规",
                };
                Ok(vec![
                    fmt_ts(r.get::<_, i64>(0)?),
                    r.get::<_, String>(1)?,
                    category,
                    lv_text.to_string(),
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                ])
            },
        )?;
        let rows: Vec<Vec<String>> = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(to_csv(&["时间", "座位", "大类", "等级", "事件", "摘要"], &rows))
    }

    /// 导出浏览记录为 CSV（含域名与标题，便于交给政教处）。
    #[allow(dead_code)] // 旧入口（兼容 / 单测）；界面导出走 export_browse_csv_filtered
    pub fn export_browse_csv(&self, from_ms: i64) -> Result<String> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT ts, seat, host, url, title, browser FROM browse WHERE ts >= ?1 ORDER BY ts",
        )?;
        let rows = stmt.query_map(params![from_ms], |r| {
            Ok(vec![
                fmt_ts(r.get::<_, i64>(0)?),
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                r.get::<_, Option<String>>(5)?.unwrap_or_default(),
            ])
        })?;
        let rows: Vec<Vec<String>> = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(to_csv(&["时间", "座位", "域名", "链接", "标题", "浏览器"], &rows))
    }

    /// 导出浏览记录为 CSV，跟随界面当前筛选：座位 / 多选域名（OR）/ 关键词（URL 或标题）。
    /// 筛选语义与 `query_browse_hosts` 完全一致（只是不分页、按时间正序）。
    pub fn export_browse_csv_filtered(
        &self,
        from_ms: i64,
        seat: Option<&str>,
        hosts: &[String],
        keyword: Option<&str>,
    ) -> Result<String> {
        let mut hosts: Vec<String> = hosts
            .iter()
            .map(|h| h.trim().to_string())
            .filter(|h| !h.is_empty())
            .collect();
        hosts.sort();
        hosts.dedup();

        let conn = self.lock();
        let mut sql = String::from(
            "SELECT ts, seat, host, url, title, browser FROM browse
             WHERE ts >= ?1
               AND (?2 = '' OR seat = ?2)
               AND (?3 = '' OR url LIKE '%' || ?3 || '%'
                            OR IFNULL(title,'') LIKE '%' || ?3 || '%')",
        );
        let mut args: Vec<rusqlite::types::Value> = vec![
            rusqlite::types::Value::Integer(from_ms),
            rusqlite::types::Value::Text(seat.unwrap_or("").to_string()),
            rusqlite::types::Value::Text(keyword.unwrap_or("").to_string()),
        ];
        if !hosts.is_empty() {
            sql.push_str(" AND host IN (");
            for i in 0..hosts.len() {
                if i > 0 {
                    sql.push(',');
                }
                sql.push('?');
            }
            sql.push(')');
            for h in &hosts {
                args.push(rusqlite::types::Value::Text(h.clone()));
            }
        }
        sql.push_str(" ORDER BY ts");
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(args.iter()), |r| {
            Ok(vec![
                fmt_ts(r.get::<_, i64>(0)?),
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                r.get::<_, Option<String>>(5)?.unwrap_or_default(),
            ])
        })?;
        let rows: Vec<Vec<String>> = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(to_csv(&["时间", "座位", "域名", "链接", "标题", "浏览器"], &rows))
    }

    /// 浏览排行「降权」：给某个 URL 形态加一次降权（clicks+1），返回累计次数。
    /// 百分比降权：每点一次综合分 ×DOWNWEIGHT_FACTOR（0.8），可多次点（×0.8^n）；
    /// 权重持久化在 browse_weights，同时在 browse_weight_history 追加一条撤销记录（支持 LIFO 撤销）。
    pub fn bump_browse_downweight(&self, shape: &str) -> Result<i64> {
        let shape = shape.trim();
        if shape.is_empty() {
            anyhow::bail!("shape 为空");
        }
        let conn = self.lock();
        let prev: i64 = conn.query_row(
            "SELECT IFNULL((SELECT clicks FROM browse_weights WHERE shape = ?1), 0)",
            params![shape],
            |r| r.get(0),
        )?;
        let now = now_ms();
        conn.execute(
            "INSERT INTO browse_weight_history (shape, prev_clicks, ts) VALUES (?1, ?2, ?3)",
            params![shape, prev, now],
        )?;
        conn.execute(
            "INSERT INTO browse_weights (shape, clicks, updated_ts) VALUES (?1, 1, ?2)
             ON CONFLICT(shape) DO UPDATE SET clicks = clicks + 1, updated_ts = excluded.updated_ts",
            params![shape, now],
        )?;
        let clicks: i64 = conn.query_row(
            "SELECT clicks FROM browse_weights WHERE shape = ?1",
            params![shape],
            |r| r.get(0),
        )?;
        Ok(clicks)
    }

    /// 撤销最近一次「降权」修改（LIFO）：弹出最后一条历史记录，把该形态的点击数恢复成点击前的值
    /// （回到 0 就删掉权重行）。返回 `Some((shape, clicks_after_undo))`；没有可撤销的记录返回 None。
    pub fn undo_browse_downweight(&self) -> Result<Option<(String, i64)>> {
        let conn = self.lock();
        let last: Option<(i64, String, i64)> = conn
            .query_row(
                "SELECT id, shape, prev_clicks FROM browse_weight_history ORDER BY id DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((id, shape, prev)) = last else {
            return Ok(None);
        };
        conn.execute("DELETE FROM browse_weight_history WHERE id = ?1", params![id])?;
        if prev <= 0 {
            conn.execute("DELETE FROM browse_weights WHERE shape = ?1", params![shape])?;
        } else {
            conn.execute(
                "UPDATE browse_weights SET clicks = ?1, updated_ts = ?2 WHERE shape = ?3",
                params![prev, now_ms(), shape],
            )?;
        }
        Ok(Some((shape, prev)))
    }

    /// 全部降权权重：shape → 点击次数（top_browse_idf 打分时应用）。
    pub fn browse_downweights(&self) -> Result<std::collections::HashMap<String, i64>> {
        let conn = self.lock();
        let mut stmt = conn.prepare("SELECT shape, clicks FROM browse_weights")?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?;
        let mut out = std::collections::HashMap::new();
        for row in rows {
            let (k, v) = row?;
            out.insert(k, v);
        }
        Ok(out)
    }

    /// **重置全部权重（不可撤销，设置页用）**：清空 browse_weights 与撤销历史，
    /// 返回清掉的权重条数。
    pub fn reset_browse_downweights(&self) -> Result<usize> {
        let conn = self.lock();
        let n = conn.execute("DELETE FROM browse_weights", [])?;
        let _ = conn.execute("DELETE FROM browse_weight_history", [])?;
        Ok(n)
    }

    /// 写入 AdGuard Home 查询日志（`uid` 去重；重复同步不重复计数）。返回实际新增条数。
    /// 元组：(uid, ts_ms, client, domain, qtype)
    pub fn insert_dns_queries(
        &self,
        rows: &[(String, i64, String, String, String)],
    ) -> Result<usize> {
        let conn = self.lock();
        let mut n = 0usize;
        for (uid, ts, client, domain, qtype) in rows {
            n += conn.execute(
                "INSERT OR IGNORE INTO dns_queries (uid, ts, client, domain, qtype)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![uid, ts, client, domain, qtype],
            )?;
        }
        Ok(n)
    }

    pub fn dns_count(&self) -> Result<i64> {
        let conn = self.lock();
        Ok(conn.query_row("SELECT COUNT(*) FROM dns_queries", [], |r| r.get(0))?)
    }

    /// DNS 查询明细：时间窗 + 关键词（域名/客户端/类型）+ 已选域名（OR）。新的在前。
    pub fn query_dns_queries(
        &self,
        from_ms: i64,
        keyword: Option<&str>,
        hosts: &[String],
        limit: i64,
    ) -> Result<Vec<serde_json::Value>> {
        let mut hosts: Vec<String> = hosts
            .iter()
            .map(|h| h.trim().to_string())
            .filter(|h| !h.is_empty())
            .collect();
        hosts.sort();
        hosts.dedup();
        let conn = self.lock();
        let mut sql = String::from(
            "SELECT ts, client, domain, qtype FROM dns_queries
             WHERE ts >= ?1
               AND (?2 = '' OR domain LIKE '%' || ?2 || '%'
                            OR client LIKE '%' || ?2 || '%'
                            OR qtype LIKE '%' || ?2 || '%')",
        );
        let mut args: Vec<rusqlite::types::Value> = vec![
            rusqlite::types::Value::Integer(from_ms),
            rusqlite::types::Value::Text(keyword.unwrap_or("").to_string()),
        ];
        if !hosts.is_empty() {
            sql.push_str(" AND domain IN (");
            for i in 0..hosts.len() {
                if i > 0 {
                    sql.push(',');
                }
                sql.push('?');
            }
            sql.push(')');
            for h in &hosts {
                args.push(rusqlite::types::Value::Text(h.clone()));
            }
        }
        sql.push_str(" ORDER BY ts DESC, id DESC LIMIT ?");
        args.push(rusqlite::types::Value::Integer(limit.clamp(1, 5_000)));
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(args.iter()), |r| {
            Ok(serde_json::json!({
                "ts": r.get::<_, i64>(0)?,
                "client": r.get::<_, String>(1)?,
                "domain": r.get::<_, String>(2)?,
                "qtype": r.get::<_, String>(3)?,
            }))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// 分批（id 游标）流式读取 `ts >= from_ms` 的 DNS 查询（供 DNS IDF 排行聚合）。
    pub fn each_dns_since<F: FnMut(DnsRow)>(
        &self,
        from_ms: i64,
        chunk: usize,
        mut f: F,
    ) -> Result<usize> {
        let chunk = chunk.clamp(1, 5_000) as i64;
        let conn = self.lock();
        let mut after_id: i64 = 0;
        let mut total = 0usize;
        loop {
            let (batch, last_id) = {
                let mut stmt = conn.prepare(
                    "SELECT id, ts, client, domain, qtype FROM dns_queries
                     WHERE ts >= ?1 AND id > ?2 ORDER BY id LIMIT ?3",
                )?;
                let rows = stmt.query_map(params![from_ms, after_id, chunk], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        DnsRow {
                            ts: r.get(1)?,
                            client: r.get(2)?,
                            domain: r.get(3)?,
                            qtype: r.get(4)?,
                        },
                    ))
                })?;
                let mut v = Vec::new();
                let mut last = after_id;
                for row in rows {
                    let (id, d) = row?;
                    last = id;
                    v.push(d);
                }
                (v, last)
            };
            if batch.is_empty() {
                break;
            }
            let got = batch.len();
            for d in batch {
                f(d);
                total += 1;
            }
            after_id = last_id;
            if got < chunk as usize {
                break;
            }
        }
        Ok(total)
    }

    /// 导出 DNS 查询为 CSV，跟随界面筛选：时间窗 / 关键词（域名、客户端、类型）/ 已选域名（OR）。
    pub fn export_dns_csv_filtered(
        &self,
        from_ms: i64,
        keyword: Option<&str>,
        hosts: &[String],
    ) -> Result<String> {
        let mut hosts: Vec<String> = hosts
            .iter()
            .map(|h| h.trim().to_string())
            .filter(|h| !h.is_empty())
            .collect();
        hosts.sort();
        hosts.dedup();
        let conn = self.lock();
        let mut sql = String::from(
            "SELECT ts, client, domain, qtype FROM dns_queries
             WHERE ts >= ?1
               AND (?2 = '' OR domain LIKE '%' || ?2 || '%'
                            OR client LIKE '%' || ?2 || '%'
                            OR qtype LIKE '%' || ?2 || '%')",
        );
        let mut args: Vec<rusqlite::types::Value> = vec![
            rusqlite::types::Value::Integer(from_ms),
            rusqlite::types::Value::Text(keyword.unwrap_or("").to_string()),
        ];
        if !hosts.is_empty() {
            sql.push_str(" AND domain IN (");
            for i in 0..hosts.len() {
                if i > 0 {
                    sql.push(',');
                }
                sql.push('?');
            }
            sql.push(')');
            for h in &hosts {
                args.push(rusqlite::types::Value::Text(h.clone()));
            }
        }
        sql.push_str(" ORDER BY ts");
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(args.iter()), |r| {
            Ok(vec![
                fmt_ts(r.get::<_, i64>(0)?),
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ])
        })?;
        let rows: Vec<Vec<String>> = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(to_csv(&["时间", "客户端", "域名", "类型"], &rows))
    }

    /// 上机记录的分桶宽度：30 分钟。
    ///
    /// 老师的要求：实际上课约 40 分钟，用 30 分钟一档既能区隔相邻两节课，
    /// 又不会把一节课切得太碎。
    pub const ATTENDANCE_BUCKET_MS: i64 = 30 * 60 * 1000;

    /// 上机记录：点名占用的「座位 ↔ 姓名」，按 30 分钟分桶（新的在前）。
    ///
    /// 兼容入口（不带筛选）= `attendance_filtered(from, limit, None, None)`。
    #[allow(dead_code)] // 保留旧签名给既有调用/测试；界面改走 attendance_filtered
    pub fn attendance(&self, from_ms: i64, limit: i64) -> Result<Vec<serde_json::Value>> {
        self.attendance_filtered(from_ms, limit, None, None)
    }

    /// 上机记录（带**机器 / 班级**筛选）。
    ///
    /// * `seat` 非空 → 只看这台机器（`seat` 精确匹配）
    /// * `class_name` 非空 → 只看这个班：班级取自该场次 `roll_roster` 里同名条目的
    ///   `class_name`（没有名单记录的手动点名 → 班级为空，不会被班级筛选命中）
    /// * 返回行多了 `className` 字段（无班级时为空串）
    pub fn attendance_filtered(
        &self,
        from_ms: i64,
        limit: i64,
        seat: Option<&str>,
        class_name: Option<&str>,
    ) -> Result<Vec<serde_json::Value>> {
        let seat = seat.unwrap_or("").trim();
        let class_name = class_name.unwrap_or("").trim();
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT (c.ts / ?2) * ?2 AS bucket, c.seat, c.name, c.ts, c.session_id,
                    IFNULL(r.class_name, '') AS class_name
             FROM roll_claims c
             LEFT JOIN roll_roster r
                    ON r.session_id = c.session_id AND r.name = c.name
             WHERE c.ts >= ?1
               AND (?4 = '' OR TRIM(c.seat) = ?4)
               AND (?5 = '' OR TRIM(IFNULL(r.class_name, '')) = ?5)
             ORDER BY c.ts DESC LIMIT ?3",
        )?;
        let rows = stmt.query_map(
            params![
                from_ms,
                Self::ATTENDANCE_BUCKET_MS,
                limit,
                seat,
                class_name
            ],
            |r| {
                let bucket: i64 = r.get(0)?;
                Ok(serde_json::json!({
                    "bucketMs": bucket,
                    "bucketEndMs": bucket + Self::ATTENDANCE_BUCKET_MS,
                    "seat": r.get::<_, String>(1)?,
                    "name": r.get::<_, String>(2)?,
                    "ts": r.get::<_, i64>(3)?,
                    "sessionId": r.get::<_, i64>(4)?,
                    "className": r.get::<_, String>(5)?,
                }))
            },
        )?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// 上机记录筛选下拉的候选值：(窗口内出现过的机器/座位, 出现过的班级)，均去重排序。
    pub fn attendance_filter_values(&self, from_ms: i64) -> Result<(Vec<String>, Vec<String>)> {
        let conn = self.lock();
        let seats: Vec<String> = {
            let mut stmt = conn.prepare(
                "SELECT DISTINCT TRIM(seat) AS s FROM roll_claims
                 WHERE ts >= ?1 AND TRIM(seat) <> '' ORDER BY s",
            )?;
            let rows = stmt.query_map(params![from_ms], |r| r.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let classes: Vec<String> = {
            let mut stmt = conn.prepare(
                "SELECT DISTINCT TRIM(r.class_name) AS cn FROM roll_claims c
                 JOIN roll_roster r ON r.session_id = c.session_id AND r.name = c.name
                 WHERE c.ts >= ?1 AND TRIM(r.class_name) <> ''
                 ORDER BY cn",
            )?;
            let rows = stmt.query_map(params![from_ms], |r| r.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        Ok((seats, classes))
    }

    /// 导出上机记录为 CSV（兼容入口：不带机器/班级筛选）。
    #[allow(dead_code)] // 保留旧签名给既有调用/测试；界面改走 export_attendance_csv_filtered
    pub fn export_attendance_csv(&self, from_ms: i64) -> Result<String> {
        self.export_attendance_csv_filtered(from_ms, None, None)
    }

    /// 导出上机记录为 CSV（带时段起止 + 机器/班级筛选；末尾附「班级」列）。
    pub fn export_attendance_csv_filtered(
        &self,
        from_ms: i64,
        seat: Option<&str>,
        class_name: Option<&str>,
    ) -> Result<String> {
        let seat = seat.unwrap_or("").trim();
        let class_name = class_name.unwrap_or("").trim();
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT (c.ts / ?2) * ?2 AS bucket, c.seat, c.name, c.ts, c.session_id,
                    IFNULL(r.class_name, '') AS class_name
             FROM roll_claims c
             LEFT JOIN roll_roster r
                    ON r.session_id = c.session_id AND r.name = c.name
             WHERE c.ts >= ?1
               AND (?3 = '' OR TRIM(c.seat) = ?3)
               AND (?4 = '' OR TRIM(IFNULL(r.class_name, '')) = ?4)
             ORDER BY c.ts",
        )?;
        let rows = stmt.query_map(
            params![from_ms, Self::ATTENDANCE_BUCKET_MS, seat, class_name],
            |r| {
                let bucket: i64 = r.get(0)?;
                Ok(vec![
                    fmt_ts(bucket),
                    fmt_ts(bucket + Self::ATTENDANCE_BUCKET_MS),
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    fmt_ts(r.get::<_, i64>(3)?),
                    r.get::<_, i64>(4)?.to_string(),
                    r.get::<_, String>(5)?,
                ])
            },
        )?;
        let rows: Vec<Vec<String>> = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(to_csv(
            &[
                "时段起",
                "时段止",
                "座位",
                "姓名",
                "提交时间",
                "点名场次",
                "班级",
            ],
            &rows,
        ))
    }

    // ---- 点名占用 ----

    /// 尝试占用一个名字。返回 true 表示本次成功占用；
    /// false 表示同一场次里已被别的机器占住（或本机已占过别的名字）。
    pub fn try_claim(&self, session_id: u64, name: &str, seat: &str) -> Result<bool> {
        let conn = self.lock();
        // 一台机器一场只能占一个名字
        let mine: Option<String> = conn
            .query_row(
                "SELECT name FROM roll_claims WHERE session_id=?1 AND seat=?2",
                params![session_id as i64, seat],
                |r| r.get(0),
            )
            .ok();
        if let Some(n) = mine {
            return Ok(n == name);
        }
        let n = conn.execute(
            "INSERT OR IGNORE INTO roll_claims (session_id, name, seat, ts)
             VALUES (?1, ?2, ?3, ?4)",
            params![session_id as i64, name, seat, now_ms()],
        )?;
        Ok(n == 1)
    }

    /// 该名字是否已被占用（用于给别的机器过滤名单）。
    pub fn claimed_names(&self, session_id: u64) -> Result<Vec<String>> {
        let conn = self.lock();
        let mut stmt =
            conn.prepare("SELECT name FROM roll_claims WHERE session_id=?1 ORDER BY name")?;
        let rows = stmt.query_map(params![session_id as i64], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// 某机器在某场次占了什么名字。
    pub fn claim_of(&self, session_id: u64, seat: &str) -> Result<Option<String>> {
        let conn = self.lock();
        let v = conn
            .query_row(
                "SELECT name FROM roll_claims WHERE session_id=?1 AND seat=?2",
                params![session_id as i64, seat],
                |r| r.get::<_, String>(0),
            )
            .ok();
        Ok(v)
    }

    /// 清理超期事件与浏览记录。
    /// 登记一个新的点名场次（= 新的一次上机）。旧场次的占用随之作废。
    pub fn start_roll_session(&self, session_id: u64) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT OR REPLACE INTO roll_sessions (session_id, started_ts) VALUES (?1, ?2)",
            params![session_id as i64, now_ms()],
        )?;
        Ok(())
    }

    /// 记下一场点名的应到名单（姓名 + 班级）。同一场重发覆盖旧名单。
    pub fn set_roll_roster(&self, session_id: u64, entries: &[(String, String)]) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "DELETE FROM roll_roster WHERE session_id = ?1",
            params![session_id as i64],
        )?;
        for (name, class) in entries {
            conn.execute(
                "INSERT OR IGNORE INTO roll_roster (session_id, name, class_name)
                 VALUES (?1, ?2, ?3)",
                params![session_id as i64, name, class],
            )?;
        }
        Ok(())
    }

    /// 一场点名的应到名单（姓名、班级，按录入顺序）。
    pub fn roll_roster(&self, session_id: u64) -> Result<Vec<(String, String)>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT name, class_name FROM roll_roster WHERE session_id = ?1 ORDER BY rowid",
        )?;
        let rows = stmt.query_map(params![session_id as i64], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// 一场点名已经签到的人（姓名、座位、时间）。
    pub fn roll_signed(&self, session_id: u64) -> Result<Vec<(String, String, i64)>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT name, seat, ts FROM roll_claims WHERE session_id = ?1 ORDER BY ts, name",
        )?;
        let rows = stmt.query_map(params![session_id as i64], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// 最近一场点名的场次号（没有就 None）。
    pub fn latest_roll_session(&self) -> Result<Option<u64>> {
        let conn = self.lock();
        let v: Option<i64> = conn
            .query_row("SELECT MAX(session_id) FROM roll_sessions", [], |r| {
                r.get(0)
            })
            .ok()
            .flatten();
        Ok(v.map(|x| x as u64))
    }

    /// 记下某座位"待老师确认"的选择（同座位只留最新一条）。
    pub fn set_roll_pending(&self, session_id: u64, seat: &str, name: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT OR REPLACE INTO roll_pending (session_id, seat, name, ts)
             VALUES (?1, ?2, ?3, ?4)",
            params![session_id as i64, seat, name, now_ms()],
        )?;
        Ok(())
    }

    /// 学生取消了选择（或已处理完）：删掉这条待确认。
    pub fn clear_roll_pending(&self, session_id: u64, seat: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "DELETE FROM roll_pending WHERE session_id = ?1 AND seat = ?2",
            params![session_id as i64, seat],
        )?;
        Ok(())
    }

    /// 一场点名里所有待确认的选择：座位、姓名、时间。
    pub fn roll_pending(&self, session_id: u64) -> Result<Vec<(String, String, i64)>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT seat, name, ts FROM roll_pending WHERE session_id = ?1 ORDER BY ts",
        )?;
        let rows = stmt.query_map(params![session_id as i64], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// 当前生效场次里，这个座位占着的名字。
    ///
    /// 只认**最新场次**：教师发起下一次点名后，上一次的锁定就不再作数。
    pub fn current_name_of(&self, seat: &str) -> Result<Option<String>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT c.name FROM roll_claims c
             JOIN (SELECT MAX(session_id) AS sid FROM roll_sessions) s
               ON c.session_id = s.sid
             WHERE c.seat = ?1 LIMIT 1",
        )?;
        let mut rows = stmt.query(params![seat])?;
        match rows.next()? {
            Some(r) => Ok(Some(r.get::<_, String>(0)?)),
            None => Ok(None),
        }
    }

    /// 教师更正姓名：把当前场次里这个座位的占用改成指定名字（None = 清空）。
    pub fn set_claim_for_seat(&self, session_id: u64, seat: &str, name: Option<&str>) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "DELETE FROM roll_claims WHERE session_id=?1 AND seat=?2",
            params![session_id as i64, seat],
        )?;
        if let Some(n) = name {
            conn.execute(
                "INSERT OR IGNORE INTO roll_claims (session_id, name, seat, ts) VALUES (?1,?2,?3,?4)",
                params![session_id as i64, n, seat, now_ms()],
            )?;
        }
        Ok(())
    }

    pub fn prune(&self) -> Result<usize> {
        let cutoff = now_ms() - RETENTION_DAYS * 86_400_000;
        let conn = self.lock();
        let a = conn.execute("DELETE FROM events WHERE ts < ?1", params![cutoff])?;
        let b = conn.execute("DELETE FROM browse WHERE ts < ?1", params![cutoff])?;
        let d = conn.execute("DELETE FROM dns_queries WHERE ts < ?1", params![cutoff])?;
        // 点名占用只对当堂有意义，超过 24 小时即可清掉。
        let _ = conn.execute(
            "DELETE FROM roll_claims WHERE ts < ?1",
            params![now_ms() - 86_400_000],
        )?;
        // 应到名单同理：跟着场次一起过期，别让库无限长。
        let _ = conn.execute(
            "DELETE FROM roll_roster WHERE session_id IN
             (SELECT session_id FROM roll_sessions WHERE started_ts < ?1)",
            params![now_ms() - 86_400_000],
        )?;
        let _ = conn.execute(
            "DELETE FROM roll_pending WHERE session_id IN
             (SELECT session_id FROM roll_sessions WHERE started_ts < ?1)",
            params![now_ms() - 86_400_000],
        )?;
        Ok(a + b + d)
    }
}

/// 把毫秒时间戳渲染成 `YYYY-MM-DD HH:MM:SS`（**本机本地时间**，跟随系统时区/夏令时）。
///
/// 走 `cladm_win::sys::local_time_from_ms`（Windows `SystemTimeToTzSpecificLocalTime`）：
/// 系统时区改了、或处于夏令时，导出 CSV / 上机记录 / 点名签到时间都会跟着变。
/// （旧版这里按 UTC 渲染，记录时间比系统钟慢几个小时。）
pub fn fmt_ts(ms: i64) -> String {
    let lt = cladm_win::sys::local_time_from_ms(ms);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        lt.year, lt.month, lt.day, lt.hour, lt.minute, lt.second
    )
}

/// 导出文件名用的本机时间戳 `YYYYMMDD-HHMMSS`（本地时间；不含 `:` 等文件名非法字符）。
pub fn fmt_stamp(ms: i64) -> String {
    let lt = cladm_win::sys::local_time_from_ms(ms);
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        lt.year, lt.month, lt.day, lt.hour, lt.minute, lt.second
    )
}

/// 渲染 CSV（RFC 4180 转义）。
pub fn to_csv(headers: &[&str], rows: &[Vec<String>]) -> String {
    let mut out = String::new();
    let esc = |s: &str| -> String {
        if s.contains(['"', ',', '\n', '\r']) {
            format!("\"{}\"", s.replace('"', "\"\""))
        } else {
            s.to_string()
        }
    };
    out.push_str(&headers.iter().map(|h| esc(h)).collect::<Vec<_>>().join(","));
    out.push_str("\r\n");
    for r in rows {
        out.push_str(&r.iter().map(|c| esc(c)).collect::<Vec<_>>().join(","));
        out.push_str("\r\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use cladm_proto::LinkState;

    fn store(tag: &str) -> (Store, PathBuf) {
        let dir = std::env::temp_dir().join(format!("cladm-store-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        (Store::open(&dir).unwrap(), dir)
    }

    #[test]
    fn browse_downweights_persist_and_reset() {
        let (s, dir) = store("dw");
        assert!(s.browse_downweights().unwrap().is_empty());
        assert_eq!(s.bump_browse_downweight("a.example/x").unwrap(), 1);
        assert_eq!(s.bump_browse_downweight("a.example/x").unwrap(), 2);
        assert_eq!(s.bump_browse_downweight("b.example/y").unwrap(), 1);
        assert_eq!(
            s.browse_downweights().unwrap().get("a.example/x").copied(),
            Some(2)
        );
        // 撤销权重修改：LIFO 弹最近一次降权（b 回到 0 删除；a 2→1→0）
        assert_eq!(
            s.undo_browse_downweight().unwrap(),
            Some(("b.example/y".to_string(), 0))
        );
        assert_eq!(
            s.browse_downweights().unwrap().get("a.example/x").copied(),
            Some(2)
        );
        assert!(!s.browse_downweights().unwrap().contains_key("b.example/y"));
        assert_eq!(
            s.undo_browse_downweight().unwrap(),
            Some(("a.example/x".to_string(), 1))
        );
        assert_eq!(
            s.browse_downweights().unwrap().get("a.example/x").copied(),
            Some(1)
        );
        assert_eq!(
            s.undo_browse_downweight().unwrap(),
            Some(("a.example/x".to_string(), 0))
        );
        assert!(s.browse_downweights().unwrap().is_empty());
        assert_eq!(s.undo_browse_downweight().unwrap(), None);
        // 重新点几下 → 重置权重：清空权重 + 撤销历史（之后无可撤销）
        assert_eq!(s.bump_browse_downweight("a.example/x").unwrap(), 1);
        assert_eq!(s.bump_browse_downweight("a.example/x").unwrap(), 2);
        assert_eq!(s.bump_browse_downweight("b.example/y").unwrap(), 1);
        assert_eq!(s.reset_browse_downweights().unwrap(), 2);
        assert!(s.browse_downweights().unwrap().is_empty());
        assert_eq!(s.undo_browse_downweight().unwrap(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn event_roundtrip_with_filters() {
        let (s, dir) = store("ev");
        s.insert_event(
            "st01",
            &Event::NetDown {
                reason: LinkState::NoCable,
                since_ms: 1,
            },
        )
        .unwrap();
        s.insert_event(
            "st02",
            &Event::KeyStuck {
                vk: 65,
                key_name: "A".into(),
                held_ms: 4000,
                repeats: 3,
                foreground_title: "记事本".into(),
            },
        )
        .unwrap();

        assert_eq!(s.query_events(None, None, None, 0, 100).unwrap().len(), 2);
        let net = s.query_events(None, Some("net"), None, 0, 100).unwrap();
        assert_eq!(net.len(), 1);
        assert_eq!(net[0]["seat"], "st01");
        assert_eq!(net[0]["alert"], true);
        assert_eq!(net[0]["level"], "high", "alert=1 → high 告警");
        let seat = s.query_events(Some("st02"), None, None, 0, 100).unwrap();
        assert_eq!(seat.len(), 1);
        assert!(seat[0]["summary"].as_str().unwrap().contains("卡键"));
        assert_eq!(seat[0]["level"], "medium", "卡键（非告警）→ medium 异常");
        let med_csv = s
            .export_events_csv_filtered(0, None, None, Some("medium"))
            .unwrap();
        assert!(med_csv.contains("等级"), "导出应带等级列: {med_csv}");
        assert!(med_csv.contains("卡键") && !med_csv.contains("断网"), "level 过滤导出: {med_csv}");
        // 分级筛选：high 只出 NetDown；medium 只出 KeyStuck；low 为空
        let high = s.query_events(None, None, Some("high"), 0, 100).unwrap();
        assert_eq!(high.len(), 1);
        assert_eq!(high[0]["seat"], "st01");
        let medium = s.query_events(None, None, Some("medium"), 0, 100).unwrap();
        assert_eq!(medium.len(), 1);
        assert_eq!(medium[0]["seat"], "st02");
        assert!(s.query_events(None, None, Some("low"), 0, 100).unwrap().is_empty());
        // 等级 + 类别取交集
        assert!(s.query_events(None, Some("net"), Some("medium"), 0, 100).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn browse_dedups_by_record_id() {
        let (s, dir) = store("br");
        let rec = BrowseRecord {
            ts_ms: now_ms(),
            url: "https://example.com/a".into(),
            title: "示例".into(),
            seat_id: "st03".into(),
            record_id: "rid-1".into(),
            ..Default::default()
        };
        s.insert_browse(&rec, "st03").unwrap();
        s.insert_browse(&rec, "st03").unwrap();
        let rows = s.query_browse(Some("st03"), None, None, 0, 50).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["host"], "example.com");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn browse_keyword_and_host_filters() {
        let (s, dir) = store("brf");
        for (i, (host, title)) in [("a.com", "数学课件"), ("b.com", "英语听力"), ("a.com", "语文")]
            .iter()
            .enumerate()
        {
            s.insert_browse(
                &BrowseRecord {
                    ts_ms: now_ms() + i as i64,
                    url: format!("https://{host}/{i}"),
                    title: (*title).into(),
                    seat_id: "st01".into(),
                    record_id: format!("r{i}"),
                    ..Default::default()
                },
                "st01",
            )
            .unwrap();
        }
        assert_eq!(s.query_browse(None, Some("a.com"), None, 0, 50).unwrap().len(), 2);
        assert_eq!(s.query_browse(None, None, Some("英语"), 0, 50).unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn browse_multi_host_or_filter_and_streaming() {
        let (s, dir) = store("brh");
        for (i, (seat, _host, url)) in [
            ("st01", "a.com", "https://a.com/x"),
            ("st02", "b.com", "https://b.com/y"),
            ("st03", "c.com", "https://c.com/z"),
            ("st01", "a.com", "https://a.com/w"),
        ]
        .iter()
        .enumerate()
        {
            s.insert_browse(
                &BrowseRecord {
                    ts_ms: now_ms() + i as i64,
                    url: (*url).into(),
                    title: format!("t{i}"),
                    seat_id: (*seat).into(),
                    record_id: format!("m{i}"),
                    ..Default::default()
                },
                seat,
            )
            .unwrap();
        }
        // 多选 A+B（OR）：a.com 两条 + b.com 一条 = 3；c.com 不在内；重复/空白项忽略
        let ab = s
            .query_browse_hosts(
                None,
                &[
                    "a.com".into(),
                    " b.com ".into(),
                    "a.com".into(),
                    "".into(),
                ],
                None,
                0,
                50,
            )
            .unwrap();
        assert_eq!(ab.len(), 3, "OR 匹配: {ab:?}");
        assert!(ab.iter().all(|r| r["host"] == "a.com" || r["host"] == "b.com"));
        // hosts 为空 → 等价旧 host=None：全量 4 条
        assert_eq!(s.query_browse_hosts(None, &[], None, 0, 50).unwrap().len(), 4);
        // 旧单 host 入口仍兼容
        assert_eq!(s.query_browse(None, Some("b.com"), None, 0, 50).unwrap().len(), 1);
        // 再叠加 seat / keyword 过滤仍然有效
        assert_eq!(
            s.query_browse_hosts(Some("st02"), &["a.com".into(), "b.com".into()], None, 0, 50)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            s.query_browse_hosts(None, &["a.com".into(), "c.com".into()], Some("t2"), 0, 50)
                .unwrap()
                .len(),
            1
        );
        // 流式分批：chunk=1 / 2 / 500 结果一样，总条数 4，排行能聚合出三个域名
        for chunk in [1usize, 2, 500] {
            let mut rk = crate::browse_rank::Ranker::new(&[]);
            let n = s.each_browse_since(0, chunk, |row| rk.push(row)).unwrap();
            assert_eq!(n, 4, "chunk={chunk}");
            assert_eq!(rk.total_rows(), 4);
            let items = rk.finish(None);
            assert!(items.iter().any(|i| i.host == "a.com"));
            assert!(items.iter().any(|i| i.host == "b.com"));
            assert!(items.iter().any(|i| i.host == "c.com"));
            assert_eq!(rk.active_seats(), 3);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn top_hosts_aggregates() {
        let (s, dir) = store("top");
        for (seat, host) in [("st01", "x.com"), ("st02", "x.com"), ("st01", "y.com")] {
            s.insert_browse(
                &BrowseRecord {
                    ts_ms: now_ms(),
                    url: format!("https://{host}/"),
                    seat_id: seat.into(),
                    record_id: format!("{seat}-{host}"),
                    ..Default::default()
                },
                seat,
            )
            .unwrap();
        }
        let top = s.top_hosts(0, 10).unwrap();
        assert_eq!(top[0]["host"], "x.com");
        assert_eq!(top[0]["visits"], 2);
        assert_eq!(top[0]["seats"], 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn seat_upsert_keeps_single_row() {
        let (s, dir) = store("seat");
        let seat = SeatInfo {
            seat_id: "st09".into(),
            hostname: "st09".into(),
            ip: "192.168.1.9".into(),
            ..Default::default()
        };
        s.upsert_seat(&seat).unwrap();
        s.upsert_seat(&SeatInfo {
            ip: "192.168.1.99".into(),
            ..seat.clone()
        })
        .unwrap();
        assert_eq!(s.stats().unwrap()["seats"], 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn csv_exports_have_headers_and_bom_friendly_text() {
        let (s, dir) = store("csv");
        s.insert_event(
            "st01",
            &Event::Tamper {
                what: "测试".into(),
                detail: "细节".into(),
            },
        )
        .unwrap();
        assert!(s.export_events_csv(0).unwrap().starts_with("时间,座位,大类,事件,摘要"));
        assert!(s.export_browse_csv(0).unwrap().starts_with("时间,座位,域名,链接,标题,浏览器"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn timestamp_formatting_is_stable() {
        // fmt_ts 现在渲染**本机本地时间**（跟随系统时区），不再固定 UTC。
        // 与本机 GetLocalTime 对照：fmt_ts(now) 应与当前本地钟同分同秒（允许跨秒/跨分 1 分钟误差）。
        let now = now_ms();
        let got = fmt_ts(now);
        assert_eq!(got.len(), 19, "YYYY-MM-DD HH:MM:SS 固定 19 位: {got}");
        assert_eq!(fmt_ts(86_400_000).len(), 19);
        assert_eq!(fmt_stamp(now).len(), 15, "YYYYMMDD-HHMMSS: {}", fmt_stamp(now));
        // 与同机 Windows 本地时间比：小时/分钟应一致（跨分钟边界最多差 1 分钟）
        let lt = cladm_win::sys::local_time();
        let want_min = lt.hour as i64 * 60 + lt.minute as i64;
        let got_min = got[11..13].parse::<i64>().unwrap() * 60 + got[14..16].parse::<i64>().unwrap();
        let diff = (want_min - got_min).abs();
        assert!(
            diff <= 1 || diff >= 1439,
            "fmt_ts(now)={got} 应为本机本地时间（GetLocalTime {:02}:{:02}）",
            lt.hour, lt.minute
        );
        // 固定时刻：与 local_time_from_ms 的结果逐字段一致（确定性）
        let ms = 1_797_600_000_000i64;
        let l2 = cladm_win::sys::local_time_from_ms(ms);
        assert_eq!(
            fmt_ts(ms),
            format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", l2.year, l2.month, l2.day, l2.hour, l2.minute, l2.second)
        );
    }

    // ---- 点名占用：不允许代点、一机一名、不可重复 ----

    #[test]
    fn claim_is_exclusive_per_session() {
        let (s, dir) = store("claim");
        assert!(s.try_claim(1, "张三", "st01").unwrap(), "首个应成功");
        assert!(!s.try_claim(1, "张三", "st02").unwrap(), "别人已占，必须拒绝");
        assert_eq!(s.claim_of(1, "st01").unwrap().as_deref(), Some("张三"));
        assert_eq!(s.claimed_names(1).unwrap(), vec!["张三".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn same_seat_cannot_take_two_names() {
        let (s, dir) = store("claim2");
        assert!(s.try_claim(1, "张三", "st01").unwrap());
        assert!(!s.try_claim(1, "李四", "st01").unwrap(), "一机只能占一个名字");
        // 重复提交同一个名字是幂等的
        assert!(s.try_claim(1, "张三", "st01").unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn different_sessions_do_not_share_claims() {
        let (s, dir) = store("claim3");
        assert!(s.try_claim(1, "张三", "st01").unwrap());
        assert!(s.try_claim(2, "张三", "st01").unwrap(), "新场次应重新可占");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn attendance_groups_by_30_minute_buckets() {
        let (s, dir) = store("att");
        // 手工指定时间戳：同一档两条、下一档一条。
        let base = 1_800_000 * 1000; // 整档边界
        {
            let conn = s.lock();
            conn.execute(
                "INSERT INTO roll_claims (session_id, name, seat, ts) VALUES (1,'张三','st01',?1)",
                params![base + 60_000],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO roll_claims (session_id, name, seat, ts) VALUES (1,'李四','st02',?1)",
                params![base + 900_000],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO roll_claims (session_id, name, seat, ts) VALUES (2,'王五','st03',?1)",
                params![base + 1_800_000 + 1_000],
            )
            .unwrap();
        }

        let rows = s.attendance(0, 100).unwrap();
        assert_eq!(rows.len(), 3);
        // 新的在前：最后一条落在下一档。
        assert_eq!(rows[0]["name"], "王五");
        assert_eq!(rows[0]["bucketMs"].as_i64().unwrap(), base + 1_800_000);
        // 档宽必须是 30 分钟。
        let b0 = rows[0]["bucketMs"].as_i64().unwrap();
        assert_eq!(
            rows[0]["bucketEndMs"].as_i64().unwrap() - b0,
            Store::ATTENDANCE_BUCKET_MS
        );
        // 前两条同档。
        assert_eq!(rows[1]["bucketMs"].as_i64().unwrap(), base);
        assert_eq!(rows[2]["bucketMs"].as_i64().unwrap(), base);

        let csv = s.export_attendance_csv(0).unwrap();
        assert!(csv.starts_with("时段起,时段止,座位,姓名,提交时间,点名场次"));
        assert!(csv.contains("张三") && csv.contains("王五"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn attendance_filters_by_seat_and_class() {
        let (s, dir) = store("attf");
        let base = 1_800_000 * 1000i64;
        // 场次 1：软件2401 张三(st01)、网络2402 李四(st02)；场次 2：软件2401 王五(st03)
        s.set_roll_roster(
            1,
            &[
                ("张三".into(), "软件2401".into()),
                ("李四".into(), "网络2402".into()),
            ],
        )
        .unwrap();
        s.set_roll_roster(2, &[("王五".into(), "软件2401".into())])
            .unwrap();
        {
            let conn = s.lock();
            conn.execute(
                "INSERT INTO roll_claims (session_id, name, seat, ts) VALUES (1,'张三','st01',?1)",
                params![base + 60_000],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO roll_claims (session_id, name, seat, ts) VALUES (1,'李四','st02',?1)",
                params![base + 120_000],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO roll_claims (session_id, name, seat, ts) VALUES (2,'王五','st03',?1)",
                params![base + 240_000],
            )
            .unwrap();
            // 手动点名（没有名单）：班级为空，不应被班级筛选命中
            conn.execute(
                "INSERT INTO roll_claims (session_id, name, seat, ts) VALUES (3,'赵六','st01',?1)",
                params![base + 300_000],
            )
            .unwrap();
        }
        let all = s.attendance(0, 100).unwrap();
        assert_eq!(all.len(), 4);
        assert_eq!(all[0]["name"], "赵六");
        assert_eq!(all[0]["className"], "");
        assert_eq!(all[1]["className"], "软件2401");

        // 机器筛选
        let st01 = s.attendance_filtered(0, 100, Some("st01"), None).unwrap();
        assert_eq!(st01.len(), 2);
        assert!(st01.iter().all(|r| r["seat"] == "st01"));

        // 班级筛选
        let cs = s
            .attendance_filtered(0, 100, None, Some("软件2401"))
            .unwrap();
        assert_eq!(cs.len(), 2);
        assert!(cs.iter().all(|r| r["className"] == "软件2401"));

        // 机器 + 班级 同时（AND）
        assert_eq!(
            s.attendance_filtered(0, 100, Some("st01"), Some("软件2401"))
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            s.attendance_filtered(0, 100, Some("st01"), Some("网络2402"))
                .unwrap()
                .len(),
            0
        );
        // 不存在的班级 → 空；空白筛选值等同不过滤
        assert_eq!(
            s.attendance_filtered(0, 100, None, Some("不存在的班"))
                .unwrap()
                .len(),
            0
        );
        assert_eq!(
            s.attendance_filtered(0, 100, Some("  "), Some(" "))
                .unwrap()
                .len(),
            4
        );

        // 下拉候选值
        let (seats, classes) = s.attendance_filter_values(0).unwrap();
        assert_eq!(seats, vec!["st01", "st02", "st03"]);
        assert_eq!(classes.len(), 2);
        assert!(classes.contains(&"软件2401".to_string()));
        assert!(classes.contains(&"网络2402".to_string()));

        // 导出：列尾有「班级」；筛选生效
        let csv = s
            .export_attendance_csv_filtered(0, None, Some("软件2401"))
            .unwrap();
        assert!(csv.starts_with("时段起,时段止,座位,姓名,提交时间,点名场次,班级"));
        assert!(csv.contains("张三") && csv.contains("王五"));
        assert!(!csv.contains("李四") && !csv.contains("赵六"));
        let csv_m = s
            .export_attendance_csv_filtered(0, Some("st02"), None)
            .unwrap();
        assert!(csv_m.contains("李四") && !csv_m.contains("张三"));
        // 兼容入口仍是全量（表头 + 4 行）
        assert_eq!(s.export_attendance_csv(0).unwrap().lines().count(), 5);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn attendance_filters_roundtrip_via_production_claim_paths() {
        let (s, dir) = store("attf2");
        let now = now_ms();
        s.start_roll_session(1).unwrap();
        s.set_roll_roster(
            1,
            &[
                ("张三".into(), "软件2401".into()),
                ("李四".into(), "软件2401".into()),
                ("王五".into(), "网络2402".into()),
            ],
        )
        .unwrap();
        assert!(s.try_claim(1, "张三", "st01").unwrap());
        assert!(s.try_claim(1, "李四", "st02").unwrap());
        assert!(s.try_claim(1, "王五", "st03").unwrap());
        let from = now - 86_400_000;
        // 不带筛选 = 3 条，且带班级
        let all = s.attendance_filtered(from, 500, None, None).unwrap();
        assert_eq!(all.len(), 3, "不带筛选应全量: {all:?}");
        assert!(all.iter().all(|r| r["className"].as_str().map(|c| !c.is_empty()).unwrap_or(false)));
        // 用下拉候选值逐个筛：每个候选值都应有结果（这正是界面做的事）
        let (seats, classes) = s.attendance_filter_values(from).unwrap();
        assert_eq!(seats.len(), 3, "seats={seats:?}");
        assert_eq!(classes.len(), 2, "classes={classes:?}");
        for seat in &seats {
            let rows = s
                .attendance_filtered(from, 500, Some(seat.as_str()), None)
                .unwrap();
            assert_eq!(rows.len(), 1, "座位 {seat} 筛选应命中 1 条");
            assert_eq!(rows[0]["seat"].as_str(), Some(seat.as_str()));
        }
        for c in &classes {
            let rows = s
                .attendance_filtered(from, 500, None, Some(c.as_str()))
                .unwrap();
            assert!(!rows.is_empty(), "班级 {c} 筛选应命中");
            assert!(rows.iter().all(|r| r["className"].as_str() == Some(c.as_str())));
        }
        // 同时选：软件2401 + st02 → 李四
        let both = s
            .attendance_filtered(from, 500, Some("st02"), Some("软件2401"))
            .unwrap();
        assert_eq!(both.len(), 1);
        assert_eq!(both[0]["name"].as_str(), Some("李四"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn current_name_follows_latest_session_only() {
        let (s, dir) = store("cur");
        // 场次 1：st01 占住「张三」
        s.start_roll_session(1).unwrap();
        assert!(s.try_claim(1, "张三", "st01").unwrap());
        assert_eq!(s.current_name_of("st01").unwrap().as_deref(), Some("张三"));
        assert_eq!(s.current_name_of("st02").unwrap(), None, "没占过的座位应为空");

        // 教师发起下一次点名 = 新的一次上机：旧占用立刻作废。
        s.start_roll_session(2).unwrap();
        assert_eq!(
            s.current_name_of("st01").unwrap(),
            None,
            "新场次开始后旧姓名不应再生效"
        );

        // 新场次里重新占名后才生效。
        assert!(s.try_claim(2, "李四", "st01").unwrap());
        assert_eq!(s.current_name_of("st01").unwrap().as_deref(), Some("李四"));

        // 教师更正姓名也要落到占用表，否则学生机还原后会把旧名字拿回来。
        s.set_claim_for_seat(2, "st01", Some("王五")).unwrap();
        assert_eq!(s.current_name_of("st01").unwrap().as_deref(), Some("王五"));
        s.set_claim_for_seat(2, "st01", None).unwrap();
        assert_eq!(s.current_name_of("st01").unwrap(), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn roll_roster_tracks_names_classes_and_signed() {
        let (s, dir) = store("roster");
        s.start_roll_session(7).unwrap();
        s.set_roll_roster(
            7,
            &[
                ("张三".to_string(), "高一(1)班".to_string()),
                ("李四".to_string(), "高一(1)班".to_string()),
                ("王五".to_string(), "".to_string()),
            ],
        )
        .unwrap();
        assert!(s.try_claim(7, "张三", "st01").unwrap());
        assert!(!s.try_claim(7, "李四", "st01").unwrap(), "一机只能占一个");

        let roster = s.roll_roster(7).unwrap();
        assert_eq!(roster.len(), 3);
        assert_eq!(roster[0], ("张三".to_string(), "高一(1)班".to_string()));
        assert_eq!(roster[2].1, "", "没班级的要能区分出来");

        let signed = s.roll_signed(7).unwrap();
        assert_eq!(signed.len(), 1);
        assert_eq!(signed[0].0, "张三");
        assert_eq!(signed[0].1, "st01");

        // 未签到 = 应到 - 已签（这里只有张三签了）。
        let claimed: Vec<String> = signed.iter().map(|(n, _, _)| n.clone()).collect();
        let missing: Vec<&String> = roster
            .iter()
            .map(|(n, _)| n)
            .filter(|n| !claimed.contains(n))
            .collect();
        assert_eq!(missing, vec!["李四", "王五"]);

        assert_eq!(s.latest_roll_session().unwrap(), Some(7));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn known_seats_survive_and_can_be_forgotten() {
        let (s, dir) = store("known");
        let seat = SeatInfo {
            seat_id: "st17".into(),
            hostname: "PC17".into(),
            ip: "10.0.0.17".into(),
            mac: "aa-bb".into(),
            user: "u".into(),
            os: "win".into(),
            agent_version: "0.1.0".into(),
        };
        s.upsert_seat(&seat).unwrap();

        // 断线后仍在档案里（在线表里已经没有它了）。
        let known = s.known_seats().unwrap();
        assert_eq!(known.len(), 1);
        assert_eq!(known[0]["seatId"], "st17");
        assert_eq!(known[0]["hostname"], "PC17");
        assert!(known[0]["lastSeen"].as_i64().unwrap() > 0);

        // 可以删除。
        assert_eq!(s.forget_seat("st17").unwrap(), 1);
        assert!(s.known_seats().unwrap().is_empty());
        // 重复删除不报错，只是 0 行。
        assert_eq!(s.forget_seat("st17").unwrap(), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn csv_escapes_correctly() {
        let csv = to_csv(
            &["名称", "备注"],
            &[vec!["张三".into(), "含,逗号".into()], vec!["李四".into(), "含\"引号".into()]],
        );
        assert!(csv.contains("\"含,逗号\""));
        assert!(csv.contains("\"含\"\"引号\""));
        assert!(csv.starts_with("名称,备注\r\n"));
    }
}
