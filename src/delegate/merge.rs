use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MergeTaskInput {
    pub id: String,
    pub task_id: Option<String>,
    pub status: String,
    pub exit_code: i32,
    pub base_head: Option<String>,
    pub commit_sha: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MergeTaskReadiness {
    pub id: String,
    pub task_id: Option<String>,
    pub commit_sha: Option<String>,
    pub base_head: Option<String>,
    pub ready: bool,
    pub can_fast_forward: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch_applies_cleanly: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_cleanly: Option<bool>,
    pub files: Vec<String>,
    pub overlapping_files: Vec<String>,
    pub conflict_files: Vec<String>,
    pub reason: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MergePairConflict {
    pub left: String,
    pub right: String,
    pub conflict: bool,
    pub checked: bool,
    pub overlapping_files: Vec<String>,
    pub conflict_files: Vec<String>,
    pub reason: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MergeBaseMismatch {
    pub id: String,
    pub base_head: Option<String>,
    pub expected_base_head: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MergeReadiness {
    pub schema_version: u32,
    pub available: bool,
    pub reason: Option<String>,
    pub base_head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_head: Option<String>,
    pub tasks: Vec<MergeTaskReadiness>,
    pub pairs: Vec<MergePairConflict>,
    pub direct_merge_candidates: Vec<String>,
    pub suggested_order: Vec<String>,
    pub different_bases: Vec<MergeBaseMismatch>,
    pub merge_preflight_ms: u64,
}

#[derive(Clone)]
struct TaskDiff {
    id: String,
    files: Vec<String>,
    patch: PathBuf,
}

pub fn preflight(root: Option<&Path>, inputs: &[MergeTaskInput]) -> MergeReadiness {
    let started = Instant::now();
    let mut result = MergeReadiness {
        schema_version: 2,
        ..Default::default()
    };
    let Some(root) = root else {
        result.reason = Some("workspace_root_unavailable".into());
        result.merge_preflight_ms = started.elapsed().as_millis() as u64;
        return result;
    };
    let Ok(temp) = tempfile::tempdir() else {
        result.reason = Some("temporary_index_unavailable".into());
        result.merge_preflight_ms = started.elapsed().as_millis() as u64;
        return result;
    };
    let Some(target_head) = current_target_head(root) else {
        result.reason = Some("target_head_unavailable".into());
        result.merge_preflight_ms = started.elapsed().as_millis() as u64;
        return result;
    };
    let target_branch = current_target_branch(root);
    result.target_head = Some(target_head.clone());
    let Some(index) = TemporaryMergeIndex::new(root, temp.path()) else {
        result.reason = Some("temporary_object_store_unavailable".into());
        result.merge_preflight_ms = started.elapsed().as_millis() as u64;
        return result;
    };
    let mut diffs = Vec::<TaskDiff>::new();
    let mut tasks = Vec::<MergeTaskReadiness>::new();
    for input in inputs {
        let mut task = MergeTaskReadiness {
            id: input.id.clone(),
            task_id: input.task_id.clone(),
            commit_sha: input.commit_sha.clone(),
            base_head: input.base_head.clone(),
            ready: false,
            can_fast_forward: false,
            target_head: Some(target_head.clone()),
            target_branch: target_branch.clone(),
            patch_applies_cleanly: None,
            merge_cleanly: None,
            files: Vec::new(),
            overlapping_files: Vec::new(),
            conflict_files: Vec::new(),
            reason: "not_completed".into(),
        };
        if input.exit_code != 0 || input.status == "skipped" {
            tasks.push(task);
            continue;
        }
        let (Some(base), Some(commit)) = (input.base_head.as_deref(), input.commit_sha.as_deref())
        else {
            task.reason = "missing_commit_artifact".into();
            tasks.push(task);
            continue;
        };
        let artifact = (|| {
            let resolved_base = resolve_commit(root, base)?;
            let resolved_commit = resolve_commit(root, commit)?;
            if !is_ancestor(root, &resolved_base, &resolved_commit)? {
                return Err("artifact_base_is_not_ancestor_of_commit".into());
            }
            let already_integrated = is_ancestor(root, &resolved_commit, &target_head)?;
            let ancestor = is_ancestor(root, &target_head, &resolved_commit)?;
            let from = if already_integrated || ancestor {
                &target_head
            } else {
                &resolved_base
            };
            let to = if already_integrated {
                &target_head
            } else {
                &resolved_commit
            };
            let (_, _, files, patch) = read_diff(root, from, to)?;
            Ok::<_, String>((
                resolved_base,
                resolved_commit,
                files,
                patch,
                ancestor,
                already_integrated,
            ))
        })();
        match artifact {
            Ok((resolved_base, resolved_commit, files, patch, ancestor, already_integrated)) => {
                task.base_head = Some(resolved_base);
                task.commit_sha = Some(resolved_commit);
                task.files = files.clone();
                if patch.len() > 32 * 1024 * 1024 {
                    task.reason = "patch_too_large".into();
                    tasks.push(task);
                    continue;
                }
                let patch_path = temp.path().join(format!("task-{}.patch", diffs.len()));
                if fs::write(&patch_path, &patch).is_err() {
                    task.reason = "temporary_patch_write_failed".into();
                    tasks.push(task);
                    continue;
                }
                if reset_index(root, &index, &target_head).is_err() {
                    task.reason = "target_index_unavailable".into();
                    tasks.push(task);
                    continue;
                }
                let applies = apply_patch(root, &index, &patch_path, ApplyMode::Check).is_ok();
                let trial = apply_patch(root, &index, &patch_path, ApplyMode::Merge);
                task.patch_applies_cleanly = Some(applies);
                task.merge_cleanly = Some(trial.is_ok());
                task.can_fast_forward = ancestor;
                task.ready = trial.is_ok();
                task.reason = if already_integrated {
                    "already_integrated"
                } else if task.ready && applies {
                    "applies_cleanly"
                } else if task.ready {
                    "merges_cleanly"
                } else {
                    "trial_merge_failed"
                }
                .into();
                if let Err(message) = trial {
                    task.conflict_files = conflict_paths(root, &index, &files, &message);
                }
                diffs.push(TaskDiff {
                    id: input.id.clone(),
                    files,
                    patch: patch_path,
                });
            }
            Err(reason) => task.reason = reason,
        }
        tasks.push(task);
    }

    let expected_base = tasks.iter().find_map(|task| task.base_head.clone());
    result.base_head = expected_base.clone();
    result.different_bases = tasks
        .iter()
        .filter(|task| task.base_head.is_some() && task.base_head != expected_base)
        .map(|task| MergeBaseMismatch {
            id: task.id.clone(),
            base_head: task.base_head.clone(),
            expected_base_head: expected_base.clone(),
        })
        .collect();

    let mut overlap_counts = BTreeMap::<String, usize>::new();
    for (i, left) in diffs.iter().enumerate() {
        for right in &diffs[i + 1..] {
            let overlapping = left
                .files
                .iter()
                .filter(|file| right.files.contains(file))
                .cloned()
                .collect::<Vec<_>>();
            for file in &overlapping {
                *overlap_counts.entry(file.clone()).or_default() += 1;
            }
            let mut pair = MergePairConflict {
                left: left.id.clone(),
                right: right.id.clone(),
                conflict: false,
                checked: false,
                overlapping_files: overlapping,
                conflict_files: Vec::new(),
                reason: "left_simulation_failed".into(),
            };
            if reset_index(root, &index, &target_head)
                .and_then(|_| apply_patch(root, &index, &left.patch, ApplyMode::Merge))
                .is_ok()
            {
                pair.checked = true;
                match apply_patch(root, &index, &right.patch, ApplyMode::Merge) {
                    Ok(()) => pair.reason = "no_conflict".into(),
                    Err(message) => {
                        pair.conflict = true;
                        pair.reason = "trial_merge_failed_after_left".into();
                        pair.conflict_files = conflict_paths(root, &index, &right.files, &message);
                    }
                }
            }
            result.pairs.push(pair);
        }
    }

    for task in &mut tasks {
        task.overlapping_files = task
            .files
            .iter()
            .filter(|file| overlap_counts.contains_key(*file))
            .cloned()
            .collect();
        task.conflict_files = task
            .conflict_files
            .iter()
            .cloned()
            .chain(
                result
                    .pairs
                    .iter()
                    .filter(|pair| pair.conflict && (pair.left == task.id || pair.right == task.id))
                    .flat_map(|pair| pair.conflict_files.iter().cloned()),
            )
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
    }
    let mut order = tasks
        .iter()
        .enumerate()
        .filter(|(_, task)| task.ready)
        .map(|(position, task)| {
            let conflicts = result
                .pairs
                .iter()
                .filter(|pair| pair.conflict && (pair.left == task.id || pair.right == task.id))
                .count();
            (conflicts, position)
        })
        .collect::<Vec<_>>();
    order.sort_unstable();
    if reset_index(root, &index, &target_head).is_ok() {
        let previous_index = temp.path().join("previous-index");
        for (_, position) in order {
            let task = &mut tasks[position];
            let Some(diff) = diffs.iter().find(|diff| diff.id == task.id) else {
                continue;
            };
            if fs::copy(&index.path, &previous_index).is_err() {
                break;
            }
            match apply_patch(root, &index, &diff.patch, ApplyMode::Merge) {
                Ok(()) => result.suggested_order.push(task.id.clone()),
                Err(message) => {
                    task.ready = false;
                    task.reason = "cumulative_trial_merge_failed".into();
                    let paths = conflict_paths(root, &index, &diff.files, &message);
                    task.conflict_files.extend(paths);
                    task.conflict_files.sort();
                    task.conflict_files.dedup();
                    if fs::copy(&previous_index, &index.path).is_err() {
                        break;
                    }
                }
            }
        }
    }
    // Only include candidates actually admitted by the cumulative simulation.
    result.direct_merge_candidates = tasks
        .iter()
        .filter(|task| {
            task.ready
                && task.can_fast_forward
                && task.conflict_files.is_empty()
                && result.suggested_order.contains(&task.id)
        })
        .map(|task| task.id.clone())
        .collect();
    let stable = current_target_head(root).as_ref() == Some(&target_head)
        && current_target_branch(root) == target_branch;
    if !stable {
        for task in &mut tasks {
            task.ready = false;
            task.can_fast_forward = false;
            task.patch_applies_cleanly = None;
            task.merge_cleanly = None;
            task.reason = "target_changed_during_preflight".into();
        }
        result.pairs.clear();
        result.direct_merge_candidates.clear();
        result.suggested_order.clear();
    }
    result.tasks = tasks;
    result.available = stable;
    result.reason = (!stable).then(|| "target_changed_during_preflight".into());
    result.merge_preflight_ms = started.elapsed().as_millis() as u64;
    result
}

fn read_diff(
    root: &Path,
    base: &str,
    commit: &str,
) -> Result<(String, String, Vec<String>, Vec<u8>), String> {
    let base = resolve_commit(root, base)?;
    let commit = resolve_commit(root, commit)?;
    let names = git(root)
        .args([
            "diff",
            "--name-only",
            "-z",
            "--no-ext-diff",
            &base,
            &commit,
            "--",
        ])
        .output()
        .map_err(|error| format!("git_diff_names_failed: {error}"))?;
    if !names.status.success() {
        return Err("git_diff_names_failed".into());
    }
    let files = String::from_utf8_lossy(&names.stdout)
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let diff = git(root)
        .args([
            "diff",
            "--binary",
            "--full-index",
            "--no-ext-diff",
            "--no-textconv",
            &base,
            &commit,
            "--",
        ])
        .output()
        .map_err(|error| format!("git_diff_failed: {error}"))?;
    if !diff.status.success() {
        return Err("git_diff_failed".into());
    }
    Ok((base, commit, files, diff.stdout))
}

fn resolve_commit(root: &Path, value: &str) -> Result<String, String> {
    if value.len() < 7 || value.len() > 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("invalid_commit_reference".into());
    }
    let output = git(root)
        .args(["rev-parse", "--verify", &format!("{value}^{{commit}}")])
        .output()
        .map_err(|error| format!("git_resolve_failed: {error}"))?;
    let resolved = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if !output.status.success()
        || !matches!(resolved.len(), 40 | 64)
        || !resolved.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err("commit_unavailable".into());
    }
    Ok(resolved)
}

fn git_string(root: &Path, args: &[&str]) -> Option<String> {
    let output = git(root).args(args).output().ok()?;
    output.status.success().then_some(())?;
    Some(String::from_utf8(output.stdout).ok()?.trim().to_owned())
}

fn current_target_head(root: &Path) -> Option<String> {
    git_string(root, &["rev-parse", "--verify", "HEAD^{commit}"])
}

fn current_target_branch(root: &Path) -> Option<String> {
    git_string(root, &["symbolic-ref", "--quiet", "HEAD"])
}

fn is_ancestor(root: &Path, old: &str, new: &str) -> Result<bool, String> {
    match git(root)
        .args(["merge-base", "--is-ancestor", old, new])
        .output()
        .map_err(|e| format!("ancestry_unverified: {e}"))?
        .status
        .code()
    {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err("ancestry_unverified".into()),
    }
}

struct TemporaryMergeIndex {
    path: PathBuf,
    repo: PathBuf,
    empty_config: PathBuf,
}

impl TemporaryMergeIndex {
    fn new(root: &Path, temp: &Path) -> Option<Self> {
        let source_objects = git_string(
            root,
            &[
                "rev-parse",
                "--path-format=absolute",
                "--git-path",
                "objects",
            ],
        )?;
        if !Path::new(&source_objects).is_absolute() || source_objects.contains(['\r', '\n']) {
            return None;
        }
        let object_format = git_string(root, &["rev-parse", "--show-object-format"])?;
        if !matches!(object_format.as_str(), "sha1" | "sha256") {
            return None;
        }
        let index = Self {
            path: temp.join("merge-index"),
            repo: temp.join("merge-repo.git"),
            empty_config: temp.join("empty-config"),
        };
        fs::write(&index.empty_config, []).ok()?;
        let init = git(temp)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", &index.empty_config)
            .args(["init", "--bare", "--quiet", "--template="])
            .arg(format!("--object-format={object_format}"))
            .arg(&index.repo)
            .output()
            .ok()?;
        init.status.success().then_some(())?;
        // Use original objects as a read-only alternate. The isolated Git
        // config excludes user-defined merge drivers and hooks.
        fs::write(
            index.repo.join("objects/info/alternates"),
            format!("{source_objects}\n"),
        )
        .ok()?;
        Some(index)
    }
}

fn reset_index(root: &Path, index: &TemporaryMergeIndex, base: &str) -> Result<(), String> {
    run_index(git_with_index(root, index).args(["read-tree", "--reset", base]))
}

enum ApplyMode {
    Check,
    Merge,
}

fn apply_patch(
    root: &Path,
    index: &TemporaryMergeIndex,
    patch: &Path,
    mode: ApplyMode,
) -> Result<(), String> {
    if fs::metadata(patch).map_err(|err| err.to_string())?.len() == 0 {
        return Ok(());
    }
    let mut command = git_with_index(root, index);
    command.args(["apply", "--cached", "--whitespace=nowarn"]);
    command.arg(match mode {
        ApplyMode::Check => "--check",
        ApplyMode::Merge => "--3way",
    });
    run_index(command.arg(patch))
}

fn run_index(command: &mut Command) -> Result<(), String> {
    let output = command
        .stdin(Stdio::null())
        .output()
        .map_err(|err| err.to_string())?;
    output
        .status
        .success()
        .then_some(())
        .ok_or_else(|| String::from_utf8_lossy(&output.stderr).into_owned())
}

fn conflict_paths(
    root: &Path,
    index: &TemporaryMergeIndex,
    files: &[String],
    diagnostic: &str,
) -> Vec<String> {
    let indexed = git_with_index(root, index)
        .args(["ls-files", "--unmerged", "-z"])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| {
            String::from_utf8_lossy(&out.stdout)
                .split('\0')
                .filter_map(|entry| entry.split_once('\t').map(|(_, path)| path.to_owned()))
                .collect::<BTreeSet<_>>()
        })
        .unwrap_or_default();
    indexed
        .into_iter()
        .chain(
            files
                .iter()
                .filter(|file| diagnostic.contains(file.as_str()))
                .cloned(),
        )
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn git(root: &Path) -> Command {
    let mut command = crate::process::background_git();
    command
        .current_dir(root)
        .args(["--no-pager", "-c", "core.quotePath=false"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0");
    clean_git_env(&mut command);
    command
}

fn git_with_index(root: &Path, index: &TemporaryMergeIndex) -> Command {
    let mut command = git(root);
    command
        .current_dir(index.repo.parent().expect("temporary Git dir has a parent"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", &index.empty_config)
        .env("GIT_INDEX_FILE", &index.path)
        .env(
            "GIT_WORK_TREE",
            index.repo.parent().expect("temporary Git worktree"),
        )
        .env("GIT_DIR", &index.repo);
    command
}

fn clean_git_env(command: &mut Command) {
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_EXTERNAL_DIFF",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
    ] {
        command.env_remove(name);
    }
}

fn normalized_repository(root: &Path) -> Option<PathBuf> {
    let top = git_string(root, &["rev-parse", "--show-toplevel"])?;
    fs::canonicalize(top)
        .ok()
        .map(crate::sandbox::strip_verbatim_prefix)
}

fn checkpoint_repo(
    root: Option<&Path>,
    item: &crate::runtime_state::BatchCheckpointItem,
) -> Option<PathBuf> {
    item.workspace_root
        .as_deref()
        .or(root)
        .and_then(normalized_repository)
}

pub fn from_checkpoint_items(
    root: Option<&Path>,
    items: &[crate::runtime_state::BatchCheckpointItem],
) -> MergeReadiness {
    let started = Instant::now();
    let mut groups = BTreeMap::<Option<PathBuf>, Vec<MergeTaskInput>>::new();
    for item in items {
        groups
            .entry(checkpoint_repo(root, item))
            .or_default()
            .push(MergeTaskInput {
                id: item.id.clone(),
                task_id: item.task_id.clone(),
                status: item.status.clone(),
                exit_code: item.exit_code.unwrap_or(1),
                base_head: item.base_head.clone(),
                commit_sha: item.commit_sha.clone(),
            });
    }
    if groups.len() == 1
        && let Some((Some(repo), inputs)) = groups.first_key_value()
    {
        return preflight(Some(repo), inputs);
    }
    let mut merged = MergeReadiness {
        schema_version: 2,
        ..Default::default()
    };
    for (repo, inputs) in groups {
        let mut group = preflight(repo.as_deref(), &inputs);
        if !group.available && group.tasks.is_empty() {
            for input in inputs {
                group.tasks.push(MergeTaskReadiness {
                    id: input.id,
                    task_id: input.task_id,
                    commit_sha: input.commit_sha,
                    base_head: input.base_head,
                    ready: false,
                    can_fast_forward: false,
                    target_head: None,
                    target_branch: None,
                    patch_applies_cleanly: None,
                    merge_cleanly: None,
                    files: Vec::new(),
                    overlapping_files: Vec::new(),
                    conflict_files: Vec::new(),
                    reason: group
                        .reason
                        .as_deref()
                        .unwrap_or("repository_unavailable")
                        .into(),
                });
            }
        }
        merged.available |= group.available;
        merged.tasks.append(&mut group.tasks);
        merged.pairs.append(&mut group.pairs);
        merged
            .direct_merge_candidates
            .append(&mut group.direct_merge_candidates);
        merged.suggested_order.append(&mut group.suggested_order);
        merged.different_bases.append(&mut group.different_bases);
    }
    let order: BTreeMap<_, _> = items
        .iter()
        .enumerate()
        .map(|(i, task)| (task.id.as_str(), i))
        .collect();
    merged
        .tasks
        .sort_by_key(|task| order.get(task.id.as_str()).copied().unwrap_or(usize::MAX));
    merged.reason = (!merged.available).then(|| "no_target_repository_available".into());
    merged.merge_preflight_ms = started.elapsed().as_millis() as u64;
    merged
}

/// Revalidate a persisted conclusion before returning it to a caller. Invalidate
/// only the affected target group; callers should rerun preflight for new HEADs.
pub fn invalidate_stale_targets(
    readiness: &mut MergeReadiness,
    root: Option<&Path>,
    items: &[crate::runtime_state::BatchCheckpointItem],
) {
    let mut targets = BTreeMap::new();
    let mut stale = BTreeSet::new();
    for task in &mut readiness.tasks {
        let Some(original) = task.target_head.as_ref() else {
            if readiness.schema_version < 2 && (task.ready || task.can_fast_forward) {
                stale.insert(task.id.clone());
            }
            continue;
        };
        let current = items
            .iter()
            .find(|item| item.id == task.id)
            .and_then(|item| item.workspace_root.as_deref().or(root))
            .and_then(|path| {
                targets
                    .entry(path.to_path_buf())
                    .or_insert_with(|| {
                        let repo = normalized_repository(path)?;
                        Some((current_target_head(&repo)?, current_target_branch(&repo)))
                    })
                    .clone()
            });
        if !current.is_some_and(|(head, branch)| &head == original && branch == task.target_branch)
        {
            stale.insert(task.id.clone());
        }
    }
    if stale.is_empty() {
        return;
    }
    for task in &mut readiness.tasks {
        if stale.contains(&task.id) {
            task.ready = false;
            task.can_fast_forward = false;
            task.patch_applies_cleanly = None;
            task.merge_cleanly = None;
            task.reason = "stale_target_rerun_preflight".into();
        }
    }
    readiness
        .pairs
        .retain(|pair| !stale.contains(&pair.left) && !stale.contains(&pair.right));
    readiness
        .direct_merge_candidates
        .retain(|id| !stale.contains(id));
    readiness.suggested_order.retain(|id| !stale.contains(id));
    readiness.available &= readiness
        .tasks
        .iter()
        .any(|task| task.target_head.is_some() && !stale.contains(&task.id));
    readiness.reason = Some("stale_target_rerun_preflight".into());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git_ok(root: &Path, args: &[&str]) -> String {
        let output = crate::process::background_git()
            .current_dir(root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    fn seed_repo(root: &Path) -> String {
        git_ok(root, &["init", "-q"]);
        git_ok(root, &["config", "user.email", "test@example.com"]);
        git_ok(root, &["config", "user.name", "Test"]);
        fs::write(root.join("worker.txt"), "original\n").unwrap();
        fs::write(root.join("target.txt"), "main\n").unwrap();
        git_ok(root, &["add", "."]);
        git_ok(root, &["commit", "-qm", "base"]);
        git_ok(root, &["rev-parse", "HEAD"])
    }

    fn checkpoint_item(
        root: &Path,
        id: &str,
        base: String,
        worker: String,
    ) -> crate::runtime_state::BatchCheckpointItem {
        crate::runtime_state::BatchCheckpointItem {
            id: id.to_owned(),
            status: "completed".into(),
            exit_code: Some(0),
            workspace_root: Some(root.to_path_buf()),
            base_head: Some(base),
            commit_sha: Some(worker),
            ..Default::default()
        }
    }

    #[test]
    fn divergent_targets_are_not_fast_forwards_and_other_repositories_stay_independent() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let a_base = seed_repo(a.path());
        let b_base = seed_repo(b.path());
        for (root, text) in [(a.path(), "worker A\n"), (b.path(), "worker B\n")] {
            git_ok(root, &["checkout", "-qb", "worker"]);
            fs::write(root.join("worker.txt"), text).unwrap();
            git_ok(root, &["commit", "-qam", text.trim()]);
        }
        let a_worker = git_ok(a.path(), &["rev-parse", "HEAD"]);
        let b_worker = git_ok(b.path(), &["rev-parse", "HEAD"]);
        git_ok(a.path(), &["checkout", "-qb", "target", &a_base]);
        fs::write(a.path().join("target.txt"), "new target\n").unwrap();
        git_ok(a.path(), &["commit", "-qam", "diverged"]);
        let a_head = git_ok(a.path(), &["rev-parse", "HEAD"]);
        git_ok(b.path(), &["checkout", "-qb", "target", &b_base]);
        let idx = git_ok(a.path(), &["rev-parse", "--git-path", "index"]);
        let original_index = fs::read(a.path().join(idx)).unwrap();
        let items = [
            checkpoint_item(a.path(), "a", a_base, a_worker),
            checkpoint_item(b.path(), "b", b_base, b_worker),
        ];
        let mut readiness = from_checkpoint_items(Some(a.path()), &items);
        assert!(readiness.available, "{readiness:?}");
        assert!(readiness.pairs.is_empty(), "{readiness:?}");
        assert!(
            readiness.tasks[0].ready && !readiness.tasks[0].can_fast_forward,
            "{readiness:?}"
        );
        assert_eq!(
            readiness.tasks[0].target_head.as_deref(),
            Some(a_head.as_str())
        );
        assert!(
            readiness.tasks[1].ready && readiness.tasks[1].can_fast_forward,
            "{readiness:?}"
        );
        assert_eq!(readiness.direct_merge_candidates, ["b"]);
        assert_eq!(
            fs::read(a.path().join(".git/index")).unwrap(),
            original_index
        );
        assert_eq!(git_ok(a.path(), &["status", "--porcelain"]), "");

        fs::write(a.path().join("worker.txt"), "conflicting target\n").unwrap();
        git_ok(a.path(), &["commit", "-qam", "another divergence"]);
        invalidate_stale_targets(&mut readiness, Some(a.path()), &items);
        assert!(!readiness.tasks[0].ready, "{readiness:?}");
        assert!(readiness.tasks[1].ready, "{readiness:?}");
        let refreshed = from_checkpoint_items(None, &items);
        assert_eq!(
            refreshed.tasks[0].merge_cleanly,
            Some(false),
            "{refreshed:?}"
        );
        assert!(
            refreshed.tasks[0]
                .conflict_files
                .contains(&"worker.txt".to_owned())
        );
    }

    #[test]
    fn preflight_detects_clean_and_conflicting_task_pairs_without_touching_worktree() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        git_ok(root, &["init", "-q"]);
        git_ok(root, &["config", "user.email", "test@example.com"]);
        git_ok(root, &["config", "user.name", "Test"]);
        fs::write(root.join("shared.txt"), "one\ntwo\nthree\n").unwrap();
        fs::write(root.join("other.txt"), "base\n").unwrap();
        git_ok(root, &["add", "."]);
        git_ok(root, &["commit", "-qm", "base"]);
        let base = git_ok(root, &["rev-parse", "HEAD"]);

        git_ok(root, &["checkout", "-qb", "left"]);
        fs::write(root.join("shared.txt"), "ONE\ntwo\nthree\n").unwrap();
        git_ok(root, &["commit", "-qam", "left"]);
        let left = git_ok(root, &["rev-parse", "HEAD"]);

        git_ok(root, &["checkout", "-qb", "right", &base]);
        fs::write(root.join("shared.txt"), "one\ntwo\nTHREE\n").unwrap();
        fs::write(root.join("other.txt"), "changed\n").unwrap();
        git_ok(root, &["commit", "-qam", "right"]);
        let right = git_ok(root, &["rev-parse", "HEAD"]);
        git_ok(root, &["checkout", "-q", &base]);

        let readiness = preflight(
            Some(root),
            &[
                MergeTaskInput {
                    id: "left".into(),
                    task_id: Some("t_left".into()),
                    status: "completed".into(),
                    exit_code: 0,
                    base_head: Some(base.clone()),
                    commit_sha: Some(left),
                },
                MergeTaskInput {
                    id: "right".into(),
                    task_id: Some("t_right".into()),
                    status: "completed".into(),
                    exit_code: 0,
                    base_head: Some(base),
                    commit_sha: Some(right),
                },
            ],
        );
        assert!(readiness.available);
        assert!(readiness.tasks.iter().all(|task| task.ready));
        assert!(readiness.pairs[0].checked);
        assert!(
            readiness.pairs[0]
                .overlapping_files
                .contains(&"shared.txt".to_string())
        );
        assert_eq!(git_ok(root, &["status", "--porcelain"]), "");
    }
    #[test]
    fn probe_merge_triple() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        let run = |args: &[&str]| git_ok(root, args);
        run(&["init", "-q"]);
        run(&["config", "user.email", "unit@example.com"]);
        run(&["config", "user.name", "Unit"]);
        run(&["config", "core.autocrlf", "false"]);
        fs::write(root.join("f.txt"), "one\ntwo\nthree\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "base"]);
        let base = run(&["rev-parse", "HEAD"]);
        let mut inputs = vec![];
        for (id, path, body) in [
            ("A", ".gitattributes", "f.txt -merge\n"),
            ("B", "f.txt", "ONE\ntwo\nthree\n"),
            ("C", "f.txt", "one\ntwo\nTHREE\n"),
        ] {
            run(&["checkout", "-qb", id, &base]);
            fs::write(root.join(path), body).unwrap();
            run(&["add", "."]);
            run(&["commit", "-qm", id]);
            inputs.push(MergeTaskInput {
                id: id.into(),
                task_id: None,
                status: "completed".into(),
                exit_code: 0,
                base_head: Some(base.clone()),
                commit_sha: Some(run(&["rev-parse", "HEAD"])),
            });
        }
        run(&["checkout", "-q", &base]);
        let index = fs::read(root.join(".git/index")).unwrap();
        let r = preflight(Some(root), &inputs);
        assert_eq!(index, fs::read(root.join(".git/index")).unwrap());
        assert_eq!(run(&["status", "--porcelain"]), "");
        assert!(r.pairs.iter().all(|p| p.checked && !p.conflict));
        assert_eq!(r.tasks[2].reason, "cumulative_trial_merge_failed");
        assert!(!r.tasks[2].ready);
        assert!(r.tasks[2].can_fast_forward);
        assert_eq!(r.direct_merge_candidates, ["A", "B"]);
        assert_eq!(r.suggested_order, ["A", "B"]);
    }
}
