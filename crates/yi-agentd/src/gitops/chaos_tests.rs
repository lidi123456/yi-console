//! Deterministic multi-seed concurrent chaos tests for `gitops`:
//! 1. Concurrent worktree lifecycle (`worktree_add_with`, `worktree_remove`, `worktrees_with`,
//!    `worktree_prune_excluding_with_hook`, `resolve_available_branch_name`) verifying zero
//!    `.git/worktrees` registry corruption, zero escapes outside `worktree_root`, and bijective
//!    active worktree listings after settling.
//! 2. Interleaved `capture_checkpoint`, `restore_checkpoint`, `discard`, `commit`, and concurrent
//!    `changes_with` (`GIT_OPTIONAL_LOCKS=0`) under dirty tracked, staged, renamed, and untracked
//!    files verifying byte-exact restoration, exact tree SHA parity, and zero leftover `.lock` files.

use super::*;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_add(0x9e37_79b9_7f4a_7c15))
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn next_usize(&mut self, bound: usize) -> usize {
        debug_assert!(bound > 0);
        (self.next_u64() % (bound as u64)) as usize
    }
}

fn run_git_checked(cwd: &Path, args: &[&str]) {
    let out = git(cwd, args).expect("failed to spawn git");
    assert!(
        out.status.success(),
        "git {args:?} failed in {}: {}",
        cwd.display(),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_chaos_repo(repo: &Path) {
    std::fs::create_dir_all(repo).unwrap();
    run_git_checked(repo, &["init", "-q", "-b", "main"]);
    run_git_checked(repo, &["config", "user.email", "chaos@yi-console.local"]);
    run_git_checked(repo, &["config", "user.name", "Yi Chaos"]);
    run_git_checked(repo, &["config", "core.autocrlf", "false"]);
    std::fs::write(repo.join(".gitignore"), "ignored.log\n").unwrap();
    std::fs::write(repo.join("alpha.txt"), "alpha-v0\nline-2\n").unwrap();
    std::fs::write(repo.join("beta.txt"), "beta-v0\n").unwrap();
    std::fs::create_dir_all(repo.join("sub")).unwrap();
    std::fs::write(repo.join("sub/gamma.txt"), "gamma-v0\n").unwrap();
    run_git_checked(repo, &["add", "."]);
    run_git_checked(repo, &["commit", "-qm", "initial"]);
}

fn collect_lock_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_dir() {
            collect_lock_files(&path, out);
        } else if entry.file_name().to_string_lossy().ends_with(".lock") {
            out.push(path);
        }
    }
}

fn assert_no_git_lock_files(repo: &Path, ctx: &str) {
    let mut locks = Vec::new();
    collect_lock_files(&repo.join(".git"), &mut locks);
    assert!(locks.is_empty(), "{ctx}: leftover git lock files: {locks:?}");
}

fn assert_worktree_registry_bijection(
    repo: &Path,
    wt_root: &Path,
    expected_linked: &BTreeMap<String, String>,
    ctx: &str,
) {
    let main_cwd = repo.to_string_lossy().into_owned();
    let listed = worktrees_with(&main_cwd, false)
        .unwrap_or_else(|e| panic!("{ctx}: worktrees_with failed: {e:#}"));
    let items = listed["worktrees"]
        .as_array()
        .unwrap_or_else(|| panic!("{ctx}: missing worktrees array: {listed}"));

    let main_key = canonical_path_key(&main_cwd);
    let root_key = canonical_path_key(&wt_root.to_string_lossy());
    let root_prefix = format!("{root_key}/");

    let mut main_count = 0usize;
    let mut actual_linked: HashSet<String> = HashSet::new();
    for w in items {
        let wp = w["path"].as_str().expect("worktree entry path");
        let wkey = canonical_path_key(wp);
        if w["isMain"].as_bool().unwrap_or(false) {
            main_count += 1;
            assert_eq!(wkey, main_key, "{ctx}: main worktree path mismatch");
            continue;
        }
        assert!(
            !w["prunable"].as_bool().unwrap_or(false),
            "{ctx}: corrupted/prunable worktree entry left behind: {w}"
        );
        assert!(
            wkey.starts_with(&root_prefix),
            "{ctx}: worktree escaped worktree_root ({root_key}): {wp}"
        );
        assert!(
            Path::new(wp).is_dir() && Path::new(wp).join(".git").is_file(),
            "{ctx}: linked worktree missing dir or .git file: {wp}"
        );
        assert!(
            actual_linked.insert(wkey),
            "{ctx}: duplicate worktree entry returned for {wp}"
        );
    }
    assert_eq!(main_count, 1, "{ctx}: expected exactly one main worktree");

    let expected_keys: HashSet<String> = expected_linked.keys().cloned().collect();
    assert_eq!(
        actual_linked, expected_keys,
        "{ctx}: worktree listing not bijective with settled active set"
    );

    // Inspect `.git/worktrees` admin directory directly for orphaned or corrupted metadata.
    let admin_dir = repo.join(".git").join("worktrees");
    let mut admin_count = 0usize;
    if admin_dir.is_dir() {
        for entry in std::fs::read_dir(&admin_dir).unwrap().flatten() {
            let p = entry.path();
            assert!(
                p.is_dir() && p.join("gitdir").is_file() && p.join("HEAD").is_file(),
                "{ctx}: corrupted .git/worktrees entry: {}",
                p.display()
            );
            admin_count += 1;
        }
    }
    assert_eq!(
        admin_count,
        expected_linked.len(),
        "{ctx}: .git/worktrees admin count diverged from active linked worktrees"
    );
    assert_no_git_lock_files(repo, ctx);
}

fn read_working_tree_map_rec(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let name = entry.file_name();
        let name_s = name.to_string_lossy();
        if dir == root && (name_s == ".git" || name_s == "ignored.log") {
            continue;
        }
        let path = entry.path();
        let ft = entry.file_type().unwrap();
        if ft.is_dir() {
            read_working_tree_map_rec(root, &path, out);
        } else if ft.is_file() {
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            out.insert(rel, std::fs::read(&path).unwrap());
        }
    }
}

fn read_working_tree_map(root: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    read_working_tree_map_rec(root, root, &mut out);
    out
}

fn canonical_temp_base(tmp: &Path) -> PathBuf {
    let canon = tmp.canonicalize().unwrap_or_else(|_| tmp.to_path_buf());
    PathBuf::from(native_worktree_path(&canon.to_string_lossy()))
}

#[test]
fn chaos_concurrent_worktree_lifecycle_and_branch_collisions() {
    let tmp = tempfile::tempdir().unwrap();
    let base = canonical_temp_base(tmp.path());
    let repo = base.join("repo");
    let wt_root = base.join("wt-root");
    std::fs::create_dir_all(&wt_root).unwrap();
    init_chaos_repo(&repo);
    let main_cwd = repo.to_string_lossy().into_owned();

    // Canonical path key -> raw path string for all currently active linked worktrees.
    let mut active: BTreeMap<String, String> = BTreeMap::new();
    let mut total_added = 0usize;
    let mut total_pruned = 0usize;

    for seed in 0u64..12 {
        let mut rng = SplitMix64::new(0x7007_1000_0000_0000 ^ seed);
        let ctx = format!("worktree-chaos seed={seed}");

        // Escape attempts must always be rejected without creating any state.
        assert!(
            worktree_add_with(&wt_root, &main_cwd, "../escape", None, None, false, false).is_err(),
            "{ctx}: traversal worktree name must be rejected"
        );
        assert!(
            worktree_remove(&wt_root, &main_cwd, true, false).is_err(),
            "{ctx}: removing main repo outside worktree_root must be rejected"
        );

        match seed % 4 {
            // Mode 0: Race two threads trying to create the exact same worktree name & branch.
            0 => {
                let name = format!("race-s{seed}");
                let branch = format!("feat/race-s{seed}");
                let (r1, r2) = std::thread::scope(|s| {
                    let wt_r = wt_root.as_path();
                    let cwd_r = main_cwd.as_str();
                    let n_r = name.as_str();
                    let b_r = branch.as_str();
                    let t1 = s.spawn(move || {
                        worktree_add_with(wt_r, cwd_r, n_r, Some(b_r), None, false, false)
                    });
                    let t2 = s.spawn(move || {
                        worktree_add_with(wt_r, cwd_r, n_r, Some(b_r), None, false, false)
                    });
                    (t1.join().unwrap(), t2.join().unwrap())
                });
                let mut winners = Vec::new();
                for res in [r1, r2] {
                    if let Ok(v) = res {
                        winners.push(v["path"].as_str().unwrap().to_string());
                    }
                }
                assert!(
                    winners.len() <= 1,
                    "{ctx}: duplicate concurrent worktree_add_with must admit at most one winner"
                );
                for wp in winners {
                    active.insert(canonical_path_key(&wp), wp);
                    total_added += 1;
                }
            }

            // Mode 1: Distinct concurrent adds + live `worktrees_with` reader.
            1 => {
                let name_a = format!("par-a-s{seed}");
                let name_b = format!("par-b-s{seed}");
                let br_a = format!("topic/s{seed}-a");
                let br_b = format!("topic/s{seed}-b");
                let (ra, rb, rl) = std::thread::scope(|s| {
                    let wt_r = wt_root.as_path();
                    let cwd_r = main_cwd.as_str();
                    let na = name_a.as_str();
                    let nb = name_b.as_str();
                    let ba = br_a.as_str();
                    let bb = br_b.as_str();
                    let ta = s.spawn(move || {
                        worktree_add_with(wt_r, cwd_r, na, Some(ba), None, false, false)
                    });
                    let tb = s.spawn(move || {
                        worktree_add_with(wt_r, cwd_r, nb, Some(bb), None, false, false)
                    });
                    let tl = s.spawn(move || worktrees_with(cwd_r, false));
                    (ta.join().unwrap(), tb.join().unwrap(), tl.join().unwrap())
                });
                assert!(rl.is_ok(), "{ctx}: concurrent worktrees_with failed: {rl:?}");
                for res in [ra, rb] {
                    if let Ok(v) = res {
                        let wp = v["path"].as_str().unwrap().to_string();
                        active.insert(canonical_path_key(&wp), wp);
                        total_added += 1;
                    }
                }
            }

            // Mode 2: Concurrent add + remove of an unrelated active worktree + branch collision resolution.
            2 => {
                let remove_victim = if !active.is_empty() {
                    let idx = rng.next_usize(active.len());
                    active.iter().nth(idx).map(|(k, v)| (k.clone(), v.clone()))
                } else {
                    None
                };
                // Resolve a colliding branch name against existing branches & slash hierarchy.
                let desired = if seed == 2 { "main" } else { "topic" };
                let resolved = resolve_available_branch_name(&repo, desired)
                    .unwrap_or_else(|e| panic!("{ctx}: resolve_available_branch_name failed: {e:#}"));
                assert_ne!(
                    resolved.to_ascii_lowercase(),
                    "main",
                    "{ctx}: collision resolver must never return existing branch `main`"
                );
                let name_new = format!("mix-s{seed}");
                let (r_add, r_rem, r_res) = std::thread::scope(|s| {
                    let wt_r = wt_root.as_path();
                    let cwd_r = main_cwd.as_str();
                    let repo_r = repo.as_path();
                    let nn = name_new.as_str();
                    let br = resolved.as_str();
                    let victim_path = remove_victim.as_ref().map(|(_, vp)| vp.as_str());
                    let t_add = s.spawn(move || {
                        worktree_add_with(wt_r, cwd_r, nn, Some(br), None, false, false)
                    });
                    let t_rem = s.spawn(move || {
                        victim_path.map(|vp| worktree_remove(wt_r, vp, true, true))
                    });
                    let t_res = s.spawn(move || resolve_available_branch_name(repo_r, "topic/sub"));
                    (
                        t_add.join().unwrap(),
                        t_rem.join().unwrap(),
                        t_res.join().unwrap(),
                    )
                });
                let resolved_sub = r_res.expect("resolve_available_branch_name failed");
                assert!(
                    !resolved_sub.is_empty(),
                    "{ctx}: resolved slash-child branch must be non-empty"
                );
                if let Ok(v) = r_add {
                    let wp = v["path"].as_str().unwrap().to_string();
                    active.insert(canonical_path_key(&wp), wp);
                    total_added += 1;
                }
                if let Some((vk, vp)) = remove_victim {
                    match r_rem {
                        Some(Ok(())) => {
                            active.remove(&vk);
                        }
                        Some(Err(_)) if !Path::new(&vp).exists() => {
                            // `git worktree remove` removed the directory before a subsequent `git branch -D`
                            // hit ref-lock contention: reconcile `active` only after confirming the worktree is
                            // also gone from Git's worktree registry (never left `prunable`).
                            let porcelain = git_ok(&repo, &["worktree", "list", "--porcelain"])
                                .unwrap_or_else(|e| panic!("{ctx}: git worktree list failed: {e:#}"));
                            assert!(
                                !porcelain.contains("prunable"),
                                "{ctx}: partial worktree_remove left prunable entry:\n{porcelain}"
                            );
                            let listed = worktrees_with(&main_cwd, false)
                                .unwrap_or_else(|e| panic!("{ctx}: worktrees_with failed: {e:#}"));
                            let still_listed = listed["worktrees"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .filter_map(|w| w["path"].as_str())
                                .any(|wp| canonical_path_key(wp) == vk);
                            assert!(
                                !still_listed,
                                "{ctx}: deleted worktree {vp} remained registered after partial remove error"
                            );
                            active.remove(&vk);
                        }
                        Some(Err(_)) | None => {}
                    }
                }
            }

            // Mode 3: Prune clean merged worktrees while protecting excluded, dirty, and unmerged worktrees.
            _ => {
                // Ensure at least one clean merged worktree exists to be pruned.
                let clean_name = format!("prune-clean-s{seed}");
                let clean_br = resolve_available_branch_name(&repo, &format!("tmp/clean-s{seed}")).unwrap();
                let clean_val = worktree_add_with(&wt_root, &main_cwd, &clean_name, Some(&clean_br), None, false, false).unwrap();
                let clean_path = clean_val["path"].as_str().unwrap().to_string();
                let clean_key = canonical_path_key(&clean_path);
                active.insert(clean_key.clone(), clean_path);
                total_added += 1;

                let mut exclude_keys: HashSet<String> = HashSet::new();
                let mut protected_keys: HashSet<String> = HashSet::new();
                let mut candidates: Vec<(String, String)> = active
                    .iter()
                    .filter(|(k, _)| *k != &clean_key)
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();

                if let Some((ek, _)) = candidates.pop() {
                    exclude_keys.insert(ek.clone());
                    protected_keys.insert(ek);
                }
                if let Some((dk, dp)) = candidates.pop() {
                    let wt_dir = Path::new(&dp);
                    if seed % 8 == 3 {
                        // Make worktree dirty with an untracked file.
                        std::fs::write(wt_dir.join("dirty.tmp"), b"uncommitted\n").unwrap();
                    } else {
                        // Make worktree unmerged with 1 commit ahead of main.
                        std::fs::write(wt_dir.join("ahead.txt"), format!("ahead-{seed}\n")).unwrap();
                        run_git_checked(wt_dir, &["add", "ahead.txt"]);
                        run_git_checked(wt_dir, &["commit", "-qm", "ahead commit"]);
                    }
                    protected_keys.insert(dk);
                }

                let mut hooked_keys: HashSet<String> = HashSet::new();
                let prune_res = worktree_prune_excluding_with_hook(
                    &main_cwd,
                    None,
                    true,
                    &exclude_keys,
                    |p| {
                        hooked_keys.insert(canonical_path_key(p));
                    },
                )
                .unwrap_or_else(|e| panic!("{ctx}: worktree_prune_excluding_with_hook failed: {e:#}"));

                let removed_keys: HashSet<String> = prune_res["removed"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|v| v.as_str().map(canonical_path_key))
                    .collect();
                assert!(
                    removed_keys.contains(&clean_key),
                    "{ctx}: expected clean merged worktree to be pruned: {prune_res}"
                );
                assert_eq!(
                    hooked_keys, removed_keys,
                    "{ctx}: before_remove hook set must match pruned worktree set"
                );
                for pk in &protected_keys {
                    assert!(
                        !removed_keys.contains(pk),
                        "{ctx}: protected (excluded/dirty/unmerged) worktree was wrongly pruned"
                    );
                }
                for rk in &removed_keys {
                    active.remove(rk);
                    total_pruned += 1;
                }
                assert_worktree_registry_bijection(&repo, &wt_root, &active, &ctx);
            }
        }

        // Verify git worktree list stays parseable and lock-free after every seed.
        if seed % 4 != 3 {
            let porcelain = git_ok(&repo, &["worktree", "list", "--porcelain"])
                .unwrap_or_else(|e| panic!("{ctx}: git worktree list failed: {e:#}"));
            assert!(
                !porcelain.contains("prunable"),
                "{ctx}: unexpected prunable entry in porcelain output:\n{porcelain}"
            );
            assert_no_git_lock_files(&repo, &ctx);
        }
    }

    assert!(total_added >= 8, "expected substantial worktree churn, added={total_added}");
    assert!(total_pruned >= 3, "expected prune waves to remove clean worktrees, pruned={total_pruned}");
    assert_worktree_registry_bijection(&repo, &wt_root, &active, "before-final-cleanup");

    // Tear down all remaining active worktrees and verify completely clean final registry.
    let remaining: Vec<(String, String)> = active.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    for (k, wp) in remaining {
        assert!(
            worktree_remove_best_effort(&wt_root, &wp, true, true),
            "failed to remove remaining worktree {wp}"
        );
        active.remove(&k);
    }
    assert_worktree_registry_bijection(&repo, &wt_root, &active, "final-clean");
}

struct CheckpointOracle {
    ref_name: String,
    tree_oid: String,
    files: BTreeMap<String, Vec<u8>>,
}

#[test]
fn chaos_checkpoint_restore_discard_commit_interleaving() {
    let tmp = tempfile::tempdir().unwrap();
    let base = canonical_temp_base(tmp.path());
    let repo = base.join("repo");
    init_chaos_repo(&repo);
    std::fs::write(repo.join("ignored.log"), b"keep-ignored\n").unwrap();
    let cwd = repo.to_string_lossy().into_owned();

    let mut snapshots: Vec<CheckpointOracle> = Vec::new();
    let init_ref = format!("{CHECKPOINT_PREFIX}chaos/init");
    let init_tree = capture_checkpoint(&cwd, &init_ref)
        .unwrap()
        .expect("initial checkpoint tree");
    snapshots.push(CheckpointOracle {
        ref_name: init_ref,
        tree_oid: init_tree,
        files: read_working_tree_map(&repo),
    });

    let mut commits_done = 0usize;
    let mut discards_done = 0usize;
    let mut full_restores = 0usize;
    let mut partial_restores = 0usize;

    for seed in 0u64..12 {
        let mut rng = SplitMix64::new(0xC0DE_5EED_0000_0000 ^ seed);
        let ctx = format!("ckpt-chaos seed={seed}");

        // 1. Apply deterministic working-tree mutations across tracked, staged, renamed, and untracked files.
        let alpha_body = format!("alpha-seed-{seed}-n{}\n", rng.next_u64() % 10_000);
        std::fs::write(repo.join("alpha.txt"), &alpha_body).unwrap();

        let untracked_rel = format!("nested/u_{seed}.txt");
        let untracked_path = repo.join(&untracked_rel);
        std::fs::create_dir_all(untracked_path.parent().unwrap()).unwrap();
        std::fs::write(&untracked_path, format!("untracked-{seed}\n")).unwrap();

        let mut rename_pair: Option<(String, String)> = None;
        match seed % 4 {
            0 => {
                // Modify tracked nested file.
                std::fs::create_dir_all(repo.join("sub")).unwrap();
                std::fs::write(repo.join("sub/gamma.txt"), format!("gamma-s{seed}\n")).unwrap();
            }
            1 => {
                // Stage alpha.txt and layer an unstaged edit on sub/gamma.txt.
                run_git_checked(&repo, &["add", "--", "alpha.txt"]);
                std::fs::create_dir_all(repo.join("sub")).unwrap();
                std::fs::write(repo.join("sub/gamma.txt"), format!("gamma-unstaged-s{seed}\n")).unwrap();
            }
            2 => {
                // Stage a rename between `beta.txt` and `beta_renamed.txt` when the source exists cleanly.
                let beta = repo.join("beta.txt");
                let beta_r = repo.join("beta_renamed.txt");
                if beta.is_file() && !beta_r.exists() {
                    let bytes = std::fs::read(&beta).unwrap();
                    std::fs::write(&beta_r, bytes).unwrap();
                    std::fs::remove_file(&beta).unwrap();
                    run_git_checked(&repo, &["add", "-A", "--", "beta.txt", "beta_renamed.txt"]);
                    rename_pair = Some(("beta.txt".into(), "beta_renamed.txt".into()));
                } else if beta_r.is_file() && !beta.exists() {
                    let bytes = std::fs::read(&beta_r).unwrap();
                    std::fs::write(&beta, bytes).unwrap();
                    std::fs::remove_file(&beta_r).unwrap();
                    run_git_checked(&repo, &["add", "-A", "--", "beta.txt", "beta_renamed.txt"]);
                    rename_pair = Some(("beta_renamed.txt".into(), "beta.txt".into()));
                }
            }
            _ => {
                // Delete tracked sub/gamma.txt if present so restore/discard exercises missing tracked files.
                let gamma = repo.join("sub/gamma.txt");
                if gamma.is_file() {
                    std::fs::remove_file(&gamma).unwrap();
                } else {
                    std::fs::create_dir_all(repo.join("sub")).unwrap();
                    std::fs::write(&gamma, format!("gamma-recreated-s{seed}\n")).unwrap();
                }
            }
        }

        // 2. Capture checkpoints while concurrently polling `changes_with` (`GIT_OPTIONAL_LOCKS=0`).
        if seed % 2 == 0 || snapshots.len() < 4 {
            let ref_name = format!("{CHECKPOINT_PREFIX}chaos/s-{seed}");
            let (cap_res, ch_res) = std::thread::scope(|s| {
                let cwd_r = cwd.as_str();
                let rn = ref_name.as_str();
                let reader = s.spawn(move || changes_with(cwd_r, false, None));
                let cap = capture_checkpoint(cwd_r, rn);
                (cap, reader.join().expect("changes_with reader panicked"))
            });
            let tree_oid = cap_res
                .unwrap_or_else(|e| panic!("{ctx}: capture_checkpoint failed: {e:#}"))
                .expect("expected Some(tree_oid)");
            let ch = ch_res.unwrap_or_else(|e| panic!("{ctx}: concurrent changes_with failed: {e:#}"));
            assert!(ch["repo"].is_string(), "{ctx}: changes_with missing repo");
            snapshots.push(CheckpointOracle {
                ref_name,
                tree_oid,
                files: read_working_tree_map(&repo),
            });
        }

        // 3. Interleave `commit`, `discard`, and `restore_checkpoint` while stressing concurrent status polling.
        match seed % 3 {
            // Selective commit of `alpha.txt` (and any fresh rename pair), leaving `untracked_rel` untouched.
            0 => {
                let mut selected = vec!["alpha.txt".to_string()];
                if let Some((old_p, new_p)) = rename_pair.take() {
                    for p in [old_p, new_p] {
                        let known = repo.join(&p).exists()
                            || git(&repo, &["cat-file", "-e", &format!("HEAD:{p}")])
                                .unwrap()
                                .status
                                .success()
                            || git(&repo, &["ls-files", "--error-unmatch", "--", &p])
                                .unwrap()
                                .status
                                .success();
                        if known {
                            selected.push(p);
                        }
                    }
                }
                let msg = format!("chaos commit seed {seed}");
                let (commit_res, _reader_res) = std::thread::scope(|s| {
                    let cwd_r = cwd.as_str();
                    let sel = selected.as_slice();
                    let m = msg.as_str();
                    let reader = s.spawn(move || changes_with(cwd_r, false, None));
                    let c = commit(cwd_r, sel, m);
                    (c, reader.join().expect("changes_with reader panicked"))
                });
                let committed = commit_res
                    .unwrap_or_else(|e| panic!("{ctx}: commit({selected:?}) failed: {e:#}"));
                assert!(committed["commit"].is_string(), "{ctx}: missing commit SHA");
                assert!(
                    committed.get("indexSyncWarning").is_none(),
                    "{ctx}: index sync warning: {committed}"
                );
                // Untracked file not in `selected` must remain intact in working tree.
                assert!(
                    untracked_path.is_file(),
                    "{ctx}: unselected untracked file disappeared after commit"
                );
                // Selected alpha.txt content must match HEAD now.
                let head_alpha = git(&repo, &["show", "HEAD:alpha.txt"]).unwrap();
                assert!(head_alpha.status.success());
                assert_eq!(head_alpha.stdout, alpha_body.as_bytes(), "{ctx}: committed alpha mismatch");
                commits_done += 1;
            }

            // Selective discard of modified tracked + newly created untracked files.
            1 => {
                let mut to_discard = vec!["alpha.txt".to_string(), untracked_rel.clone()];
                if let Some((old_p, new_p)) = rename_pair.take() {
                    to_discard.push(old_p);
                    to_discard.push(new_p);
                }
                let (disc_res, _reader_res) = std::thread::scope(|s| {
                    let cwd_r = cwd.as_str();
                    let td = to_discard.as_slice();
                    let reader = s.spawn(move || changes_with(cwd_r, false, None));
                    let d = discard(cwd_r, td);
                    (d, reader.join().expect("changes_with reader panicked"))
                });
                disc_res.unwrap_or_else(|e| panic!("{ctx}: discard({to_discard:?}) failed: {e:#}"));

                for rel in &to_discard {
                    let in_head = git(&repo, &["cat-file", "-e", &format!("HEAD:{rel}")])
                        .unwrap()
                        .status
                        .success();
                    if in_head {
                        let expected = git(&repo, &["show", &format!("HEAD:{rel}")]).unwrap().stdout;
                        let actual = std::fs::read(repo.join(rel))
                            .unwrap_or_else(|e| panic!("{ctx}: discarded tracked file {rel} missing: {e}"));
                        assert_eq!(actual, expected, "{ctx}: discarded {rel} does not match HEAD");
                    } else {
                        assert!(
                            !repo.join(rel).exists(),
                            "{ctx}: discarded untracked file {rel} still exists on disk"
                        );
                    }
                }
                discards_done += 1;
            }

            // Full or partial restore to a previously captured checkpoint SHA.
            _ => {
                let pick = rng.next_usize(snapshots.len());
                let snap = &snapshots[pick];
                let head_before = git_ok(&repo, &["rev-parse", "HEAD"]).unwrap();
                let do_partial = seed % 6 == 5;

                if do_partial {
                    let before = read_working_tree_map(&repo);
                    let mut subset = vec!["alpha.txt".to_string(), untracked_rel.clone()];
                    if snap.files.contains_key("sub/gamma.txt") || before.contains_key("sub/gamma.txt") {
                        subset.push("sub/gamma.txt".to_string());
                    }
                    let subset_set: HashSet<&str> = subset.iter().map(String::as_str).collect();
                    restore_checkpoint(&cwd, &snap.ref_name, Some(&subset))
                        .unwrap_or_else(|e| panic!("{ctx}: partial restore_checkpoint failed: {e:#}"));
                    let after = read_working_tree_map(&repo);
                    for p in &subset {
                        assert_eq!(
                            after.get(p),
                            snap.files.get(p),
                            "{ctx}: partial restore path `{p}` did not match snapshot {}",
                            snap.ref_name
                        );
                    }
                    for (p, bytes) in &before {
                        if !subset_set.contains(p.as_str()) {
                            assert_eq!(
                                after.get(p),
                                Some(bytes),
                                "{ctx}: partial restore mutated unselected path `{p}`"
                            );
                        }
                    }
                    for (p, bytes) in &after {
                        if !subset_set.contains(p.as_str()) {
                            assert_eq!(
                                before.get(p),
                                Some(bytes),
                                "{ctx}: partial restore created unexpected unselected path `{p}`"
                            );
                        }
                    }
                    partial_restores += 1;
                } else {
                    restore_checkpoint(&cwd, &snap.ref_name, None)
                        .unwrap_or_else(|e| panic!("{ctx}: full restore_checkpoint failed: {e:#}"));
                    let after = read_working_tree_map(&repo);
                    assert_eq!(
                        after, snap.files,
                        "{ctx}: full restore working tree diverged from snapshot {}",
                        snap.ref_name
                    );
                    let verify_ref = format!("{CHECKPOINT_PREFIX}chaos/verify");
                    let verified_tree = capture_checkpoint(&cwd, &verify_ref)
                        .unwrap()
                        .expect("verify checkpoint tree");
                    assert_eq!(
                        verified_tree, snap.tree_oid,
                        "{ctx}: restored working tree SHA diverged from snapshot {}",
                        snap.ref_name
                    );
                    full_restores += 1;
                }

                assert_eq!(
                    git_ok(&repo, &["rev-parse", "HEAD"]).unwrap(),
                    head_before,
                    "{ctx}: restore_checkpoint must never move HEAD"
                );
                assert_eq!(
                    std::fs::read(repo.join("ignored.log")).unwrap(),
                    b"keep-ignored\n",
                    "{ctx}: restore_checkpoint must never modify gitignored files"
                );
            }
        }

        // Periodic settled status query and per-seed zero-lock invariant.
        if seed % 3 == 2 {
            let settled = changes_with(&cwd, false, None)
                .unwrap_or_else(|e| panic!("{ctx}: settled changes_with failed: {e:#}"));
            assert!(settled["repo"].is_string(), "{ctx}: settled changes_with missing repo");
        }
        assert_no_git_lock_files(&repo, &ctx);
    }

    assert!(commits_done >= 4 && discards_done >= 4 && full_restores >= 2 && partial_restores >= 2);

    // Final restore back to the very first captured checkpoint verifies exact SHA parity across the entire run.
    let first = &snapshots[0];
    restore_checkpoint(&cwd, &first.ref_name, None).unwrap();
    assert_eq!(read_working_tree_map(&repo), first.files);
    let final_verify_ref = format!("{CHECKPOINT_PREFIX}chaos/verify");
    let final_tree = capture_checkpoint(&cwd, &final_verify_ref).unwrap().unwrap();
    assert_eq!(final_tree, first.tree_oid);
    let final_settled = changes_with(&cwd, false, None).unwrap();
    assert!(final_settled["repo"].is_string(), "final settled changes_with missing repo");

    // Session checkpoint cleanup removes every ref under `refs/yi/checkpoints/chaos/`.
    delete_session_checkpoints(&cwd, "chaos");
    let leftover_refs = git_ok(&repo, &["for-each-ref", &format!("{CHECKPOINT_PREFIX}chaos/")]).unwrap();
    assert!(
        leftover_refs.trim().is_empty(),
        "expected all chaos checkpoint refs to be deleted, leftover:\n{leftover_refs}"
    );
    assert_no_git_lock_files(&repo, "final-checkpoint-cleanup");
}
