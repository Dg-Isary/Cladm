//! 班级名册：点名时直接选班级，不用每次手打一列名字。
//!
//! 存储是数据目录下的 `classes.json`，结构简单、老师可以直接编辑备份。
//! 没有做成数据库表：一个学校几十个班、每班几十人，JSON 足够，
//! 而且老师换机器时拷一个文件就走。

use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// 一个班级：名字 + 学生名单（顺序就是老师录入的顺序）。
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Class {
    pub name: String,
    #[serde(default)]
    pub names: Vec<String>,
}

/// 所有班级。
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct ClassBook {
    #[serde(default)]
    pub classes: Vec<Class>,
}

fn path_of(root: &Path) -> std::path::PathBuf {
    root.join("classes.json")
}

impl ClassBook {
    pub fn load(root: &Path) -> Self {
        let p = path_of(root);
        let Ok(text) = std::fs::read_to_string(&p) else {
            return Self::default();
        };
        // 宽容解析：老师手改坏了也不该让程序起不来。
        cladm_proto::parse_json_tolerant::<ClassBook>(&text).unwrap_or_default()
    }

    pub fn save(&self, root: &Path) -> Result<()> {
        let p = path_of(root);
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir).ok();
        }
        let body = serde_json::to_vec_pretty(self).context("序列化班级失败")?;
        // 先写临时文件再改名：避免写到一半断电留下半个 JSON。
        let tmp = p.with_extension("tmp");
        std::fs::write(&tmp, body).with_context(|| format!("写入失败: {}", tmp.display()))?;
        std::fs::rename(&tmp, &p).with_context(|| format!("改名失败: {}", p.display()))?;
        Ok(())
    }

    /// 新增或覆盖同名班级。
    pub fn upsert(&mut self, class: Class) {
        match self.classes.iter_mut().find(|c| c.name == class.name) {
            Some(slot) => *slot = class,
            None => self.classes.push(class),
        }
        self.classes.sort_by(|a, b| a.name.cmp(&b.name));
    }

    pub fn remove(&mut self, name: &str) -> bool {
        let before = self.classes.len();
        self.classes.retain(|c| c.name != name);
        self.classes.len() != before
    }

    pub fn find(&self, name: &str) -> Option<&Class> {
        self.classes.iter().find(|c| c.name == name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("cladm-classes-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn roundtrip_and_upsert() {
        let d = tmp("rt");
        let mut b = ClassBook::default();
        b.upsert(Class {
            name: "高一(3)班".into(),
            names: vec!["张三".into(), "李四".into()],
        });
        b.save(&d).unwrap();

        let back = ClassBook::load(&d);
        assert_eq!(back.classes.len(), 1);
        assert_eq!(back.classes[0].names.len(), 2);

        // 同名再存是覆盖，不是追加。
        let mut b2 = back;
        b2.upsert(Class {
            name: "高一(3)班".into(),
            names: vec!["王五".into()],
        });
        assert_eq!(b2.classes.len(), 1);
        assert_eq!(b2.classes[0].names, vec!["王五".to_string()]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn missing_file_is_empty_not_an_error() {
        let d = tmp("missing");
        let b = ClassBook::load(&d);
        assert!(b.classes.is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn broken_json_does_not_panic() {
        // 老师手改坏了也不能让控制台起不来。
        let d = tmp("broken");
        std::fs::write(d.join("classes.json"), b"{ this is not json").unwrap();
        let b = ClassBook::load(&d);
        assert!(b.classes.is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn remove_reports_whether_it_did_anything() {
        let mut b = ClassBook::default();
        b.upsert(Class {
            name: "A".into(),
            names: vec![],
        });
        assert!(b.remove("A"));
        assert!(!b.remove("A"), "删不存在的应返回 false");
    }
}
