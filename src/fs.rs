use anyhow::Result;
use crossbeam_utils::sync::WaitGroup;
use jwalk::WalkDirGeneric;
use remove_dir_all::remove_dir_all;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{self, AtomicBool};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use threadpool::ThreadPool;

use crate::{common::Rule, Config, Message, PathItem};

pub fn search(
    entry: PathBuf,
    config: Config,
    tx: Sender<Message>,
    running: Arc<AtomicBool>,
) -> Result<()> {
    let config_clone = config.clone();
    let walk_dir = WalkDirGeneric::<((), Option<(usize, Vec<String>)>)>::new(entry.clone())
        .skip_hidden(false)
        .process_read_dir(move |_depth, _path, _state, children| {
            let mut checker = Checker::new(&config_clone);
            for dir_entry in children.iter().flatten() {
                if let Some(name) = dir_entry.file_name.to_str() {
                    if config_clone.exclude.contains(&name.to_string()) {
                        continue;
                    }
                    checker.check(name, dir_entry.file_type.is_dir());
                }
            }
            let matches = checker.to_matches();
            children.iter_mut().for_each(|dir_entry_result| {
                if let Ok(dir_entry) = dir_entry_result {
                    if let Some(name) = dir_entry.file_name.to_str() {
                        if config_clone.exclude.contains(&name.to_string()) {
                            dir_entry.read_children = None;
                        } else if let Some((rule_index, purges)) = matches.get(name) {
                            dir_entry.read_children = None;
                            dir_entry.client_state = Some((*rule_index, purges.to_vec()));
                        }
                    }
                }
            });
        });

    for dir_entry_result in walk_dir {
        if !running.load(atomic::Ordering::SeqCst) {
            let _ = tx.send(Message::DoneSearch);
            return Ok(());
        }
        if let Ok(dir_entry) = &dir_entry_result {
            if let Some((rule_index, purges)) = dir_entry.client_state.as_ref() {
                let rule = &config.rules[*rule_index];
                let rule_id = rule.get_id();
                let project_type = rule.get_project_type().map(|s| s.to_string());
                let entry_path = dir_entry.path();
                for purge in purges {
                    let mut path = entry_path.clone();
                    for part in purge.split('/').skip(1) {
                        path.push(part)
                    }
                    if !path.exists() {
                        continue;
                    }
                    let time = last_modified(&path).ok();
                    if let Some((expect, order)) = config.time {
                        let Some(time) = time else { continue };
                        if !compare(order, expect, (time.as_secs_f64() / 86400.0).ceil() as _) {
                            continue;
                        }
                    }

                    let size = du(&path).ok();
                    if let Some((expect, order)) = config.size {
                        let Some(size) = size else { continue };
                        if !compare(order, expect, size) {
                            continue;
                        }
                    }
                    let relative_path = path.strip_prefix(&entry)?.to_path_buf();
                    let path_item = PathItem::new(
                        path,
                        relative_path,
                        rule_id,
                        project_type.clone(),
                        time,
                        size,
                    );
                    let _ = tx.send(Message::AddPath(path_item));
                }
            }
        }
    }

    let _ = tx.send(Message::DoneSearch);

    Ok(())
}

pub fn ls(rx: Receiver<Message>) -> Result<()> {
    for message in rx {
        match message {
            Message::AddPath(path) => {
                println!("{}", path.path.display());
            }
            Message::PutError(_, message) => {
                eprintln!("{message}");
            }
            Message::DoneSearch => break,
            _ => {}
        }
    }
    Ok(())
}

pub fn delete_all(rx: Receiver<Message>) -> Result<()> {
    let wg = WaitGroup::new();
    let pool = ThreadPool::default();
    for message in rx {
        match message {
            Message::AddPath(path) => {
                spawn_delete_path(pool.clone(), path.path.clone(), wg.clone());
            }
            Message::PutError(_, message) => {
                eprintln!("{message}");
            }
            Message::DoneSearch => break,
            _ => {}
        }
    }
    wg.wait();
    Ok(())
}

fn spawn_delete_path(pool: ThreadPool, path: PathBuf, wg: WaitGroup) {
    pool.execute(move || {
        match remove_dir_all(&path) {
            Ok(_) => println!("Delete {}", path.display()),
            Err(err) => eprintln!("Failed to delete {}, {}", path.display(), err),
        }
        drop(wg);
    });
}

fn compare<T: PartialOrd>(order: Ordering, expect: T, target: T) -> bool {
    match order {
        Ordering::Less => target < expect,
        Ordering::Equal => target == expect,
        Ordering::Greater => target > expect,
    }
}

#[derive(Debug)]
struct Checker<'a, 'b> {
    rules: Vec<(&'a Rule, CheckMatches<'a, 'b>)>,
}

#[derive(Debug, Default)]
struct CheckMatches<'a, 'b> {
    purge: HashMap<&'b str, &'a Vec<String>>,
    check: HashSet<&'b str>,
}

impl<'a, 'b> Checker<'a, 'b> {
    fn new(config: &'a Config) -> Self {
        Self {
            rules: config
                .rules
                .iter()
                .map(|rule| (rule, CheckMatches::default()))
                .collect(),
        }
    }

    fn check(&mut self, name: &'b str, is_dir: bool) {
        for (rule, matches) in &mut self.rules {
            if is_dir {
                if let Some(purges) = rule.check_target(name) {
                    matches.purge.insert(name, purges);
                }
            }
            if rule.check_project(name) {
                matches.check.insert(name);
            }
        }
    }

    fn to_matches(&self) -> HashMap<String, (usize, &'a Vec<String>)> {
        let mut output = HashMap::new();
        for (index, (rule, matches)) in self.rules.iter().enumerate() {
            if !matches.purge.is_empty() && (!matches.check.is_empty() || rule.no_detect()) {
                for (name, purges) in &matches.purge {
                    output.entry(name.to_string()).or_insert((index, *purges));
                }
            }
        }
        output
    }
}

fn du(path: &Path) -> Result<u64> {
    let mut total: u64 = 0;

    for dir_entry_result in WalkDirGeneric::<((), Option<u64>)>::new(path)
        .skip_hidden(false)
        .process_read_dir(|_, _, _, dir_entry_results| {
            dir_entry_results.iter_mut().for_each(|dir_entry_result| {
                if let Ok(dir_entry) = dir_entry_result {
                    if !dir_entry.file_type.is_dir() {
                        dir_entry.client_state =
                            Some(dir_entry.metadata().map(|m| m.len()).unwrap_or_default());
                    }
                }
            })
        })
    {
        let dir_entry = dir_entry_result?;
        if let Some(len) = &dir_entry.client_state {
            total += len;
        }
    }
    Ok(total)
}

fn last_modified(path: &Path) -> Result<Duration> {
    let metadata = std::fs::metadata(path)?;
    let modified = metadata.modified()?;
    let now = SystemTime::now();
    Ok(now.duration_since(modified).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    macro_rules! assert_match_paths {
        ($id:literal, $names:expr) => {
            let none: &[&str] = &[];
            assert_match_paths!($id, $names, none);
        };
        ($id:literal, $names:expr, $matched:expr) => {
            let mut config = Config::default();
            let ret = config.add_rule($id);
            assert!(ret.is_ok());
            let mut checker = Checker::new(&config);
            for name in $names {
                checker.check(name, true);
            }
            let matches = checker.to_matches();
            let matched_names: Vec<&str> = matches.keys().map(|v| v.as_str()).collect();
            assert_eq!(matched_names, $matched);
        };
    }

    #[test]
    fn test_match_paths() {
        assert_match_paths!("target@Cargo.toml", &["target", "Cargo.toml"], &["target"]);
        assert_match_paths!("target@Cargo.toml", &["target.rs", "Cargo.toml"]);
        assert_match_paths!("Debug,Release@*.sln", &["Debug", "Demo.sln"], &["Debug"]);
    }

    #[test]
    fn test_rule_precedence_follows_config_order() {
        let mut config = Config::default();
        assert!(config.add_named_rule("first", "target@Cargo.toml").is_ok());
        assert!(config
            .add_named_rule("second", "target@package.json")
            .is_ok());
        let mut checker = Checker::new(&config);
        checker.check("target", true);
        checker.check("Cargo.toml", true);
        checker.check("package.json", true);
        let matches = checker.to_matches();
        assert_eq!(matches["target"].0, 0);
    }

    #[test]
    fn test_ignore_file_as_purge_target() {
        let mut config = Config::default();
        assert!(config.add_rule("target@Cargo.toml").is_ok());
        let mut checker = Checker::new(&config);
        checker.check("target", false);
        checker.check("Cargo.toml", false);
        assert!(checker.to_matches().is_empty());
    }
}
