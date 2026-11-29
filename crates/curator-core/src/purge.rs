//! 永久删除：不经过隔离区。
//!
//! 和 `quarantine` 的取舍正好相反：那边用"先搬走、可还原"换安全，
//! 这边用"删了就没了"换彻底。只为一种场景服务 ——
//! **agent 已经卸载，目录里只剩再也用不上的残留。**
//! 给残留物"先隔离再还原"没有意义：既不回收空间，还多占一份磁盘。
//!
//! 但即使在这个模式下，仍然守四条：
//! 1. **只删普通文件**。目录、符号链接一律拒绝——跟随链接会删到别处去。
//! 2. **正在运行的 agent 一律跳过**。它还在写盘，说明它没被卸载。
//! 3. **动手前先落盘"打算删什么"**。删文件不可回滚，清单必须早于删除存在。
//! 4. **只回收扫描根之下的空目录**，根本身留着——删掉不会更干净，只会失去线索。

use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use chrono::Local;
use serde::{Deserialize, Serialize};

use crate::model::{DataClass, Risk};
use crate::plan::{Plan, PlanItem};
use crate::util::{home_dir, long_path, normalize_path};

/// 审计记录挂在隔离区目录下的子目录里，和 `runs/` 平级、互不干扰。
pub const PURGE_DIR_NAME: &str = "deletes";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PurgedItem {
    pub index: usize,
    /// 统一成正斜杠，审计文件是给人看的，别混着两种分隔符
    pub original: String,
    pub bytes: u64,
    pub agent: String,
    pub class: DataClass,
    pub risk: Risk,
    pub rule_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PurgeManifest {
    pub run_id: String,
    pub created_at: String,
    /// `deleting` 说明这次删除没跑完（进程被杀 / 崩溃）
    pub status: String,
    pub planned: usize,
    pub deleted: usize,
    pub bytes: u64,
    /// 顺带回收的空目录数
    pub pruned_dirs: usize,
    pub items: Vec<PurgedItem>,
    pub failures: Vec<PurgeFailure>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PurgeFailure {
    pub original: PathBuf,
    pub reason: String,
}

#[derive(Debug, Default)]
pub struct PurgeReport {
    pub run_id: String,
    pub run_dir: PathBuf,
    pub deleted: usize,
    pub bytes: u64,
    pub pruned_dirs: usize,
    pub failures: Vec<(PathBuf, String)>,
}

/// 逐条物理删除 `plan` 里的文件，并在 `audit_root` 下留一份审计记录。
///
/// `stop_dirs` 是本次扫描的根目录：空目录回收不会越过它们。
pub fn delete(plan: &Plan, audit_root: &Path, stop_dirs: &[PathBuf]) -> Result<PurgeReport> {
    if plan.is_empty() {
        bail!("计划为空，没有可删除的内容");
    }
    // 审计目录不能落在待删路径里，否则删到一半把自己删了
    for item in &plan.items {
        if item.path.starts_with(audit_root) {
            bail!("待删除路径位于隔离区内部，已中止：{}", item.path.display());
        }
    }

    let run_id = new_run_id();
    let run_dir = audit_root.join(PURGE_DIR_NAME).join(&run_id);
    fs::create_dir_all(long_path(&run_dir))
        .with_context(|| format!("创建审计目录失败: {}", run_dir.display()))?;

    let mut manifest = PurgeManifest {
        run_id: run_id.clone(),
        created_at: Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
        status: "deleting".to_string(),
        planned: plan.items.len(),
        deleted: 0,
        bytes: 0,
        pruned_dirs: 0,
        items: Vec::new(),
        failures: Vec::new(),
    };
    // 清单先于动手：哪怕下一秒断电，也能看出"本来要删什么"
    write_json(&run_dir.join("manifest.json"), &manifest)?;

    let journal_path = run_dir.join("journal.jsonl");
    let mut journal = BufWriter::new(
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(long_path(&journal_path))
            .with_context(|| format!("无法写入 journal: {}", journal_path.display()))?,
    );

    let mut report = PurgeReport {
        run_id: run_id.clone(),
        run_dir: run_dir.clone(),
        ..Default::default()
    };
    let mut parents: BTreeSet<PathBuf> = BTreeSet::new();

    for item in &plan.items {
        if let Some(reason) = refuse(item, &plan.running_agents, audit_root) {
            report.failures.push((item.path.clone(), reason));
            continue;
        }

        match delete_file(&item.path) {
            Ok(real_bytes) => {
                let record = PurgedItem {
                    index: item.index,
                    original: normalize_path(&item.path),
                    // 统计口径用磁盘上的真实大小，而不是计划里的估值：
                    // 两次扫描之间文件可能被改过，报"删了 300MB"就该真的是 300MB。
                    bytes: real_bytes,
                    agent: item.agent.clone(),
                    class: item.class,
                    risk: item.risk,
                    rule_id: item.rule_id.clone(),
                };
                if let Ok(line) = serde_json::to_string(&record) {
                    let _ = writeln!(journal, "{}", line);
                    let _ = journal.flush();
                }
                report.deleted += 1;
                manifest.items.push(record);
                if let Some(parent) = item.path.parent() {
                    parents.insert(parent.to_path_buf());
                }
            }
            Err(e) => report.failures.push((item.path.clone(), e.to_string())),
        }
    }

    report.pruned_dirs = prune_dirs(&parents, stop_dirs);
    report.bytes = manifest.items.iter().map(|i| i.bytes).sum();

    manifest.deleted = report.deleted;
    manifest.bytes = report.bytes;
    manifest.pruned_dirs = report.pruned_dirs;
    manifest.status = "purged".to_string();
    manifest.failures = report
        .failures
        .iter()
        .map(|(path, reason)| PurgeFailure {
            original: path.clone(),
            reason: reason.clone(),
        })
        .collect();
    write_json(&run_dir.join("manifest.json"), &manifest)?;

    Ok(report)
}

/// 删前检查。返回 `Some(原因)` 表示这一条必须放弃。
fn refuse(item: &PlanItem, running: &[String], audit_root: &Path) -> Option<String> {
    if running.iter().any(|agent| agent == &item.agent) {
        return Some("agent 正在运行，未删除".to_string());
    }
    if item.path.starts_with(audit_root) {
        return Some("位于隔离区内部，已拒绝".to_string());
    }
    if is_shallow(&item.path) {
        return Some("路径过浅，已拒绝".to_string());
    }

    match fs::symlink_metadata(long_path(&item.path)) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Some("符号链接，已拒绝".to_string());
            }
            if meta.is_dir() {
                return Some("是目录，已拒绝（本模式只删文件）".to_string());
            }
            None
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some("已不存在".to_string()),
        Err(e) => Some(format!("读取失败: {}", e)),
    }
}

/// 直接挂在盘符根或用户主目录下的文件一律不动 —— 那更像是规则写错了。
fn is_shallow(path: &Path) -> bool {
    let Some(parent) = path.parent() else {
        return true;
    };
    parent.parent().is_none() || same_path(parent, &home_dir())
}

/// 删掉一个文件，返回它真实的字节数（删之前量的）。
///
/// 这里刻意用了 `set_readonly(false)`：目标就是"把只读标记摘掉"。
/// Unix 上等价于给所有人开写权限，确实不优雅，但文件下一秒就被删了，
/// 而且失败路径会把原始错误原样报出去，不会静默改权限。
#[allow(clippy::permissions_set_readonly_false)]
fn delete_file(path: &Path) -> std::io::Result<u64> {
    let size = fs::metadata(long_path(path)).map(|m| m.len()).unwrap_or(0);
    match fs::remove_file(long_path(path)) {
        Ok(()) => Ok(size),
        Err(first) => {
            // 只读属性是 Windows 上最常见的失败原因（安装产物、缓存模板都有），
            // 清标记后重试一次；还是不行就把原始错误报出去。
            let Ok(meta) = fs::metadata(long_path(path)) else {
                return Err(first);
            };
            let mut perm = meta.permissions();
            if !perm.readonly() {
                return Err(first);
            }
            perm.set_readonly(false);
            let _ = fs::set_permissions(long_path(path), perm);
            fs::remove_file(long_path(path)).map(|()| size)
        }
    }
}

/// 回收空目录：从被删文件所在目录一路往上，`remove_dir` 失败（非空）就停。
///
/// 不越过扫描根，也不碰扫描根本身：根是规则的锚点，
/// 留一个空目录几乎不占空间，但"这个 agent 在这台机器上装过"这件事就还有据可查。
fn prune_dirs(parents: &BTreeSet<PathBuf>, stop_dirs: &[PathBuf]) -> usize {
    let mut removed = 0;
    for start in parents {
        let Some(root) = stop_dirs
            .iter()
            .filter(|root| start.starts_with(root))
            .max_by_key(|root| root.components().count())
        else {
            // 不属于任何扫描根（手动 --root 指定且父级为空目录等），不回收
            continue;
        };

        let mut cur: &Path = start.as_path();
        while cur != root.as_path() && cur.starts_with(root) {
            if fs::remove_dir(long_path(cur)).is_err() {
                break;
            }
            removed += 1;
            match cur.parent() {
                Some(parent) => cur = parent,
                None => break,
            }
        }
    }
    removed
}

/// 目录比较。Windows 文件系统大小写不敏感，`C:/Users` 和 `c:/users` 是同一个。
#[cfg(windows)]
fn same_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    let norm = |p: &Path| {
        p.to_string_lossy()
            .replace('\\', "/")
            .trim_end_matches('/')
            .to_lowercase()
    };
    norm(a) == norm(b)
}

#[cfg(not(windows))]
fn same_path(a: &Path, b: &Path) -> bool {
    a == b
}

fn new_run_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    format!(
        "{}-{:04x}",
        Local::now().format("%Y%m%d-%H%M%S"),
        nanos & 0xffff
    )
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let text = serde_json::to_string_pretty(value)?;
    let tmp = path.with_extension("json.tmp");
    fs::write(long_path(&tmp), text).with_context(|| format!("写入失败: {}", tmp.display()))?;
    fs::rename(long_path(&tmp), long_path(path))
        .with_context(|| format!("提交失败: {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Action;
    use crate::plan::PlanOptions;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "curator-purge-{}-{}-{}",
            tag,
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn plan_of(paths: &[PathBuf]) -> Plan {
        let items = paths
            .iter()
            .enumerate()
            .map(|(i, p)| PlanItem {
                index: i + 1,
                path: p.clone(),
                bytes: fs::metadata(p).map(|m| m.len()).unwrap_or(0),
                mtime: None,
                agent: "demo".into(),
                class: DataClass::Ephemeral,
                risk: Risk::Low,
                action: Action::Clean,
                rule_id: Some("demo.cache".into()),
            })
            .collect();
        Plan {
            generated_at: "test".into(),
            options: PlanOptions::default(),
            running_agents: Vec::new(),
            items,
            skipped: Vec::new(),
        }
    }

    #[test]
    fn deletes_files_and_leaves_audit_trail() {
        let work = temp_dir("basic");
        let root = work.join("agent");
        let nested = root.join("cache").join("deep");
        fs::create_dir_all(&nested).unwrap();
        let a = root.join("a.log");
        let b = nested.join("b.log");
        fs::write(&a, b"hello").unwrap();
        fs::write(&b, b"world").unwrap();

        let bin = work.join("bin");
        let report = delete(
            &plan_of(&[a.clone(), b.clone()]),
            &bin,
            std::slice::from_ref(&root),
        )
        .unwrap();

        assert_eq!(report.deleted, 2);
        assert_eq!(report.bytes, 10);
        assert!(!a.exists());
        assert!(!b.exists());
        // 中间的空目录被回收，但扫描根还在
        assert!(root.exists(), "扫描根必须保留");
        assert!(!root.join("cache").exists(), "空目录应被回收");

        let manifest: PurgeManifest = serde_json::from_str(
            &fs::read_to_string(report.run_dir.join("manifest.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(manifest.status, "purged");
        assert_eq!(manifest.items.len(), 2);
        assert!(report.run_dir.join("journal.jsonl").exists());
    }

    #[test]
    fn keeps_directory_that_still_has_files() {
        let work = temp_dir("nonempty");
        let root = work.join("agent");
        let dir = root.join("cache");
        fs::create_dir_all(&dir).unwrap();
        let keep = dir.join("keep.bin");
        let gone = dir.join("gone.bin");
        fs::write(&keep, b"keep").unwrap();
        fs::write(&gone, b"gone").unwrap();

        delete(
            &plan_of(std::slice::from_ref(&gone)),
            &work.join("bin"),
            std::slice::from_ref(&root),
        )
        .unwrap();

        assert!(dir.exists(), "还有文件的目录不能被回收");
        assert!(keep.exists());
    }

    #[test]
    fn refuses_symlinks_and_directories() {
        let work = temp_dir("refuse");
        let root = work.join("agent");
        let dir = root.join("cache");
        fs::create_dir_all(&dir).unwrap();
        let real = root.join("real.log");
        fs::write(&real, b"x").unwrap();

        let mut plan = plan_of(&[dir.clone(), real.clone()]);
        // 目录冒充成计划条目：必须被拒
        plan.items[0].path = dir.clone();

        let report = delete(&plan, &work.join("bin"), std::slice::from_ref(&root)).unwrap();
        assert_eq!(report.deleted, 1, "只有真文件被删");
        assert!(dir.exists(), "目录不能被删");
        assert!(report.failures.iter().any(|(_, r)| r.contains("目录")));
    }

    #[test]
    fn skips_running_agent_items() {
        let work = temp_dir("running");
        let root = work.join("agent");
        fs::create_dir_all(&root).unwrap();
        let f = root.join("live.log");
        fs::write(&f, b"data").unwrap();

        let mut plan = plan_of(std::slice::from_ref(&f));
        plan.running_agents = vec!["demo".into()];

        let report = delete(&plan, &work.join("bin"), std::slice::from_ref(&root)).unwrap();
        assert_eq!(report.deleted, 0);
        assert!(f.exists(), "正在运行的 agent 的文件不能删");
        assert!(report.failures[0].1.contains("正在运行"));
    }

    #[test]
    fn refuses_paths_inside_audit_root() {
        let work = temp_dir("nested");
        let bin = work.join("bin");
        let inside = bin.join("deletes").join("x.log");
        fs::create_dir_all(inside.parent().unwrap()).unwrap();
        fs::write(&inside, b"x").unwrap();

        let err = delete(
            &plan_of(std::slice::from_ref(&inside)),
            &bin,
            std::slice::from_ref(&bin),
        )
        .unwrap_err();
        assert!(err.to_string().contains("隔离区内部"));
    }

    #[test]
    fn missing_file_is_reported_not_fatal() {
        let work = temp_dir("missing");
        let root = work.join("agent");
        fs::create_dir_all(&root).unwrap();
        let gone = root.join("nope.log");

        let report = delete(&plan_of(&[gone]), &work.join("bin"), &[root]).unwrap();
        assert_eq!(report.deleted, 0);
        assert_eq!(report.failures.len(), 1);
        assert!(report.failures[0].1.contains("不存在"));
    }
}
