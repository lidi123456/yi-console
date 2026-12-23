use super::branches::{active_conflict_op, detect_default_branch, parse_status_branch_track};
use super::naming::{safe_name, CITY_NAMES};
use super::review::{parse_diff_git_header, read_line_capped};
use super::status_commit::{
    commit_with_options, estimate_cmdline_utf16, parse_git_version, supports_merge_tree_write_tree,
    WINDOWS_CMDLINE_MAX,
};
use super::*;
use serde_json::{json, Value};

#[test]
fn worktrees_live_under_the_root_and_only_there_can_be_removed() {
    let d = tempfile::tempdir().unwrap();
    let repo = d.path().join("my repo");
    std::fs::create_dir_all(&repo).unwrap();
    let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
    run(&["init", "-q"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    std::fs::write(repo.join("a.txt"), "1\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "init"]);
    let root = d.path().join("wt");
    let cwd = repo.to_string_lossy().to_string();
    assert!(worktree_add(&root, &cwd, "../x", None, None).is_err());
    assert!(worktree_add(&root, &cwd, "t1", Some("--bad"), None).is_err());
    let r = worktree_add(&root, &cwd, "t1", None, None).unwrap();
    let path = r["path"].as_str().unwrap().to_string();
    assert_eq!(r["branch"], "tmp/t1");
    assert!(Path::new(&path).join("a.txt").exists());
    assert!(Path::new(&path).starts_with(&root));
    // The same name again is refused
    assert!(worktree_add(&root, &cwd, "t1", Some("feat/other"), None).is_err());
    // The repo itself is not under the root
    assert!(worktree_remove(&root, &cwd, false, false).is_err());
    worktree_remove(&root, &path, false, true).unwrap();
    assert!(!Path::new(&path).exists());
    assert!(git_ok(&repo, &["branch", "--list", "tmp/t1"]).unwrap().trim().is_empty());
}

#[test]
fn session_worktree_env_detect_and_clean_check() {
    let d = tempfile::tempdir().unwrap();
    let repo = d.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let run = |dir: &Path, a: &[&str]| assert!(git(dir, a).unwrap().status.success(), "{a:?}");
    run(&repo, &["init", "-q", "-b", "main"]);
    run(&repo, &["config", "user.email", "t@t"]);
    run(&repo, &["config", "user.name", "t"]);
    run(&repo, &["config", "core.autocrlf", "false"]);
    std::fs::write(repo.join(".gitignore"), ".env*\nnode_modules/\n").unwrap();
    std::fs::write(repo.join("src.txt"), "hello\n").unwrap();
    run(&repo, &["add", "."]);
    run(&repo, &["commit", "-qm", "init"]);

    run(&repo, &["checkout", "-qb", "feat/v2"]);
    std::fs::write(repo.join("v2.txt"), "v2\n").unwrap();
    run(&repo, &["add", "."]);
    run(&repo, &["commit", "-qm", "feat v2"]);
    run(&repo, &["checkout", "-q", "main"]);

    // Ignored .env and node_modules should carry over into the session worktree without dirtying git status
    std::fs::write(repo.join(".env.local"), "TOKEN=abc\n").unwrap();
    std::fs::create_dir_all(repo.join("node_modules/pkg")).unwrap();
    std::fs::write(repo.join("node_modules/pkg/index.js"), "module.exports = 1;\n").unwrap();

    let wt_root = d.path().join("wt");
    let main_cwd = repo.to_string_lossy().to_string();
    assert!(detect_existing_worktree(&main_cwd).is_none());

    // Spawn from explicit base branch `feat/v2` (uses temporary `tmp/*` placeholder when no explicit branch is given)
    let (wt_path, wt) = worktree_add_session(&wt_root, &main_cwd, "s1", None, None, Some("feat/v2"), false).unwrap();
    assert_eq!(wt.branch, "tmp/s1");
    assert_eq!(wt.base_branch.as_deref(), Some("feat/v2"));
    assert!(Path::new(&wt_path).join("v2.txt").exists());
    assert!(Path::new(&wt_path).join(".env.local").exists());
    assert!(Path::new(&wt_path).join("node_modules/pkg/index.js").exists());
    assert!(git_ok(Path::new(&wt_path), &["status", "--porcelain"]).unwrap().trim().is_empty());
    assert!(worktree_is_clean_and_merged(&wt_path, &wt));

    let detected = detect_existing_worktree(&wt_path).unwrap();
    assert_eq!(detected.branch, "tmp/s1");
    assert_eq!(detected.base_branch.as_deref(), Some("main"));

    // Uncommitted changes must block automatic cleanup
    std::fs::write(Path::new(&wt_path).join("src.txt"), "dirty\n").unwrap();
    assert!(!worktree_is_clean_and_merged(&wt_path, &wt));

    // Ahead commits with a clean working tree must ALSO block automatic cleanup
    run(Path::new(&wt_path), &["add", "src.txt"]);
    run(Path::new(&wt_path), &["commit", "-qm", "wt work"]);
    assert!(!worktree_is_clean_and_merged(&wt_path, &wt));

    // Explicit removal cleans directory + temp branch without touching main repo's node_modules
    assert!(worktree_remove_best_effort(&wt_root, &wt_path, true, true));
    assert!(!Path::new(&wt_path).exists());
    assert!(git_ok(&repo, &["branch", "--list", "tmp/s1"]).unwrap().trim().is_empty());
    assert!(repo.join("node_modules/pkg/index.js").exists());
}

#[test]
fn branch_naming_prefix_slug_and_parse_helpers() {
    assert_eq!(format_temporary_worktree_branch("amber-fox"), "tmp/amber-fox");
    assert_eq!(format_temporary_worktree_branch("tmp/amber-fox"), "tmp/amber-fox");
    assert_eq!(format_temporary_worktree_branch("/kyoto/"), "tmp/kyoto");

    let def = yi_proto::DaemonSettings::default();
    assert!(effective_session_auto_rename(&def));
    assert!(effective_allow_ai_session_rename(&def));
    assert!(effective_allow_ai_worktree_rename(&def));
    assert_eq!(effective_session_naming_prompt(&def), DEFAULT_SESSION_NAMING_PROMPT);
    assert_eq!(effective_worktree_naming_prompt(&def), DEFAULT_WORKTREE_NAMING_PROMPT);

    let custom_prompts = yi_proto::DaemonSettings {
        session_auto_rename: Some(false),
        allow_ai_session_rename: Some(false),
        allow_ai_worktree_rename: Some(true),
        session_naming_prompt: Some("  Always use English title  ".into()),
        worktree_naming_prompt: Some("Use team/feat/<slug>".into()),
        ..Default::default()
    };
    assert!(!effective_session_auto_rename(&custom_prompts));
    assert!(!effective_allow_ai_session_rename(&custom_prompts));
    assert!(effective_allow_ai_worktree_rename(&custom_prompts));
    assert_eq!(effective_session_naming_prompt(&custom_prompts), "Always use English title");
    assert_eq!(effective_worktree_naming_prompt(&custom_prompts), "Use team/feat/<slug>");

    // Legacy fallback: allow_ai_worktree_rename inherits allow_ai_session_rename when unset
    let legacy_dis = yi_proto::DaemonSettings {
        allow_ai_session_rename: Some(false),
        ..Default::default()
    };
    assert!(!effective_allow_ai_worktree_rename(&legacy_dis));

    let en_prompt = "Fix white screen when deleting AI review side chat";
    let en_branch = derive_semantic_branch(en_prompt).unwrap();
    assert!(en_branch.starts_with("fix/white-screen"), "{en_branch}");
    assert!(is_strong_ascii_branch(en_prompt, &en_branch));

    assert_eq!(
        derive_semantic_branch("Bugfix login timeout").as_deref(),
        Some("fix/login-timeout")
    );
    assert_eq!(
        derive_semantic_branch("Implement SideChatTab branch rename").as_deref(),
        Some("feat/sidechattab-branch-rename")
    );
    assert_eq!(
        derive_semantic_branch("Optimize history import speed").as_deref(),
        Some("refactor/history-import-speed")
    );
    assert_eq!(
        derive_semantic_branch("Document relay handshake").as_deref(),
        Some("docs/relay-handshake")
    );
    assert_eq!(
        derive_semantic_branch("Startup crash on Windows").as_deref(),
        Some("fix/startup-crash-windows")
    );

    let zh_prompt = "排查删除 ai 审阅旁路后白屏的问题";
    if let Some(zh_branch) = derive_semantic_branch(zh_prompt) {
        assert!(!is_strong_ascii_branch(zh_prompt, &zh_branch));
    }
    let zh_mixed = "新增 SideChatTab 分支重命名功能";
    let zh_mixed_branch = derive_semantic_branch(zh_mixed).unwrap();
    assert_eq!(zh_mixed_branch, "sidechattab");
    assert!(!is_strong_ascii_branch(zh_mixed, &zh_mixed_branch));

    // Semantic prefixes (feat/, fix/, custom prefixes) are preserved intact
    assert_eq!(
        parse_generated_branch_name("```text\nfeat/fix-worktree-rename\n```"),
        Some("feat/fix-worktree-rename".to_string())
    );
    assert_eq!(
        parse_generated_branch_name("`fix/login-timeout`"),
        Some("fix/login-timeout".to_string())
    );
    assert_eq!(
        parse_generated_branch_name("feat/PROJ-123-add-oauth"),
        Some("feat/PROJ-123-add-oauth".to_string())
    );
    assert_eq!(
        parse_generated_branch_name("`add-dark-mode`"),
        Some("add-dark-mode".to_string())
    );
    assert_eq!(parse_generated_branch_name("ok"), None);
    assert_eq!(parse_generated_branch_name("feat/"), None);
    assert_eq!(parse_generated_branch_name("release/"), None);
    assert_eq!(parse_generated_branch_name("team/feat/"), None);
    assert_eq!(parse_generated_branch_name("/feat/leading"), None);
    assert_eq!(parse_generated_branch_name("feat//double"), None);
    assert_eq!(parse_generated_branch_name("HEAD"), None);
    assert_eq!(parse_generated_branch_name("head"), None);
    assert_eq!(parse_generated_branch_name("feat/../escape"), None);
    assert_eq!(parse_generated_branch_name("feat/foo.lock"), None);
    // 80-char truncation landing right on `.lock` must still be rejected
    let lock_at_80 = format!("feat/{}.lock-extra", "a".repeat(70));
    assert_eq!(parse_generated_branch_name(&lock_at_80), None);

    // Opening and closing <yi-session-naming> tags inside custom prompts are escaped to protect prefix/suffix block boundaries
    let injected_prompt = yi_proto::DaemonSettings {
        session_naming_prompt: Some("Keep <yi-session-naming> <YI-SESSION-NAMING> short </yi-session-naming> and </YI-SESSION-NAMING> safe".into()),
        worktree_naming_prompt: Some("Use <yi-session-naming> team/feat </yi-session-naming>".into()),
        ..Default::default()
    };
    assert!(has_custom_worktree_naming_prompt(&injected_prompt));
    assert!(!has_custom_worktree_naming_prompt(&def));
    let esc_s = effective_session_naming_prompt(&injected_prompt);
    assert!(!esc_s.to_ascii_lowercase().contains("<yi-session-naming>"), "{esc_s}");
    assert!(!esc_s.to_ascii_lowercase().contains("</yi-session-naming>"), "{esc_s}");
    let esc_w = effective_worktree_naming_prompt(&injected_prompt);
    assert!(!esc_w.to_ascii_lowercase().contains("<yi-session-naming>"), "{esc_w}");
    assert!(!esc_w.to_ascii_lowercase().contains("</yi-session-naming>"), "{esc_w}");
}

#[test]
fn codename_styles_and_collision_avoidance() {
    let def = yi_proto::DaemonSettings::default();
    assert_eq!(effective_worktree_codename_style(&def), yi_proto::WorktreeCodenameStyle::Nature);
    assert_eq!(effective_worktree_naming_mode(&def), yi_proto::WorktreeNamingMode::Mcp);
    assert!(effective_allow_ai_session_rename(&def));
    assert!(effective_allow_ai_worktree_rename(&def));

    let legacy_off = yi_proto::DaemonSettings { worktree_auto_rename: Some(false), ..Default::default() };
    assert_eq!(effective_worktree_naming_mode(&legacy_off), yi_proto::WorktreeNamingMode::Off);
    let explicit_mode = yi_proto::DaemonSettings {
        worktree_auto_rename: Some(false),
        worktree_naming_mode: Some(yi_proto::WorktreeNamingMode::BackgroundCli),
        ..Default::default()
    };
    assert_eq!(effective_worktree_naming_mode(&explicit_mode), yi_proto::WorktreeNamingMode::BackgroundCli);

    let d = tempfile::tempdir().unwrap();
    let repo = d.path().join("repo");
    let wt_root = d.path().join("wt");
    std::fs::create_dir_all(&repo).unwrap();
    let run = |dir: &Path, a: &[&str]| assert!(git(dir, a).unwrap().status.success(), "{a:?}");
    run(&repo, &["init", "-q", "-b", "main"]);
    run(&repo, &["config", "user.email", "t@t"]);
    run(&repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("a.txt"), "1\n").unwrap();
    run(&repo, &["add", "."]);
    run(&repo, &["commit", "-qm", "init"]);
    let repo = main_repo_root(&repo).unwrap();

    let cwd = repo.to_string_lossy().to_string();
    let nature1 = pick_worktree_codename(&wt_root, &cwd, "11111111-1111-1111-1111-111111111111", yi_proto::WorktreeCodenameStyle::Nature);
    assert!(nature1.contains('-') && safe_name(&nature1), "{nature1}");
    // Colliding folder and branch forces a distinct second codename
    std::fs::create_dir_all(worktree_repo_dir(&wt_root, &repo).join(&nature1)).unwrap();
    let nature2 = pick_worktree_codename(&wt_root, &cwd, "11111111-1111-1111-1111-111111111111", yi_proto::WorktreeCodenameStyle::Nature);
    assert_ne!(nature2, nature1);
    assert!(safe_name(&nature2), "{nature2}");

    let city1 = pick_worktree_codename(&wt_root, &cwd, "22222222-2222-2222-2222-222222222222", yi_proto::WorktreeCodenameStyle::City);
    assert!(CITY_NAMES.contains(&city1.as_str()), "{city1}");
    run(&repo, &["branch", &format!("tmp/{city1}")]);
    let city2 = pick_worktree_codename(&wt_root, &cwd, "22222222-2222-2222-2222-222222222222", yi_proto::WorktreeCodenameStyle::City);
    assert_ne!(city2, city1);

    let sid1 = pick_worktree_codename(&wt_root, &cwd, "33333333-3333-3333-3333-333333333333", yi_proto::WorktreeCodenameStyle::ShortId);
    assert_eq!(sid1, "s-33333333");
    run(&repo, &["branch", "tmp/s-33333333"]);
    let sid2 = pick_worktree_codename(&wt_root, &cwd, "33333333-3333-3333-3333-333333333333", yi_proto::WorktreeCodenameStyle::ShortId);
    assert_eq!(sid2, "s-33333333-2");

    let sanitized = sanitize_worktree_folder_name(&wt_root, &cwd, "feat/my-branch").unwrap();
    assert_eq!(sanitized, "feat-my-branch");
    std::fs::create_dir_all(worktree_repo_dir(&wt_root, &repo).join("feat-my-branch")).unwrap();
    assert_eq!(sanitize_worktree_folder_name(&wt_root, &cwd, "feat/my-branch").as_deref(), Some("feat-my-branch-2"));
}

#[test]
fn rename_branch_and_collision_resolution_in_worktree() {
    let d = tempfile::tempdir().unwrap();
    let repo = d.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let run = |dir: &Path, a: &[&str]| assert!(git(dir, a).unwrap().status.success(), "{a:?}");
    run(&repo, &["init", "-q", "-b", "main"]);
    run(&repo, &["config", "user.email", "t@t"]);
    run(&repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("a.txt"), "1\n").unwrap();
    run(&repo, &["add", "."]);
    run(&repo, &["commit", "-qm", "init"]);

    run(&repo, &["branch", "feat/taken"]);
    run(&repo, &["branch", "feat/nested/child"]);
    assert_eq!(resolve_available_branch_name(&repo, "feat/taken").unwrap(), "feat/taken-2");
    assert_eq!(resolve_available_branch_name(&repo, "feat/nested").unwrap(), "feat/nested-2");

    // Parent ref blocks nested child -> flattens `/` to `-`
    run(&repo, &["branch", "topic"]);
    assert_eq!(resolve_available_branch_name(&repo, "topic/sub").unwrap(), "topic-sub");

    let wt_root = d.path().join("wt");
    let (wt_path, wt) = worktree_add_session(&wt_root, &repo.to_string_lossy(), "s-1111", None, None, None, true).unwrap();
    assert_eq!(wt.branch, "tmp/s-1111");
    assert!(wt.temporary_branch);

    // Invalid branch name rejected
    assert!(rename_branch(&wt_path, None, "--bad", false).is_err());
    assert!(rename_branch(&wt_path, None, "bad branch", false).is_err());
    // Manual collision / hierarchy conflicts rejected when resolve_collision = false
    assert!(rename_branch(&wt_path, None, "feat/taken", false).is_err());
    assert!(rename_branch(&wt_path, None, "feat/nested", false).is_err());
    assert!(rename_branch(&wt_path, None, "topic/sub", false).is_err());

    // No-op same name returns changed: false
    let same = rename_branch(&wt_path, None, "tmp/s-1111", false).unwrap();
    assert_eq!(same["changed"], false);

    // Collision-resolving auto-rename picks suffixed branch
    let auto = rename_branch(&wt_path, Some("tmp/s-1111"), "feat/taken", true).unwrap();
    assert_eq!(auto["oldBranch"], "tmp/s-1111");
    assert_eq!(auto["branch"], "feat/taken-2");
    assert_eq!(auto["changed"], true);
    assert_eq!(current_branch(Path::new(&wt_path)).as_deref(), Some("feat/taken-2"));

    // Manual rename moves to custom branch cleanly without changing directory
    let manual = rename_branch(&wt_path, None, "feat/custom-name", false).unwrap();
    assert_eq!(manual["oldBranch"], "feat/taken-2");
    assert_eq!(manual["branch"], "feat/custom-name");
    assert_eq!(current_branch(Path::new(&wt_path)).as_deref(), Some("feat/custom-name"));

    // Detached HEAD refuses implicit rename
    run(Path::new(&wt_path), &["checkout", "--detach", "HEAD"]);
    assert!(rename_branch(&wt_path, None, "feat/any", false).is_err());
}

#[test]
fn changes_discard_commit() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    let run = |a: &[&str]| assert!(git(p, a).unwrap().status.success(), "{a:?}");
    run(&["init", "-q"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    run(&["config", "core.autocrlf", "false"]);
    std::fs::write(p.join("a.txt"), "1\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "init"]);
    std::fs::write(p.join("a.txt"), "2\n").unwrap();
    std::fs::write(p.join("b.txt"), "new\n").unwrap();
    let cwd = p.display().to_string();
    let c = changes(&cwd).unwrap();
    let files = c["files"].as_array().unwrap();
    assert_eq!(files.len(), 2);
    assert!(files.iter().any(|f| f["path"] == "b.txt" && f["status"] == "new"));
    let fast = changes_with(&cwd, false, None).unwrap();
    let fast = fast["files"].as_array().unwrap();
    assert!(fast.iter().all(|f| f["diff"] == ""));
    // Line counts come back even without diffs: a.txt changed one line (+1 -1), b.txt is a new one-line file
    let a = fast.iter().find(|f| f["path"] == "a.txt").unwrap();
    assert_eq!((a["added"].as_u64(), a["deleted"].as_u64()), (Some(1), Some(1)));
    let b = fast.iter().find(|f| f["path"] == "b.txt").unwrap();
    assert_eq!((b["added"].as_u64(), b["deleted"].as_u64()), (Some(1), Some(0)));
    let one = changes_with(&cwd, true, Some(&["a.txt".to_string()])).unwrap();
    let one = one["files"].as_array().unwrap();
    assert_eq!(one.len(), 1);
    assert!(one[0]["diff"].as_str().unwrap().contains("+2"));
    assert!(files.iter().any(|f| f["path"] == "a.txt" && f["diff"].as_str().unwrap().contains("+2")));
    commit(&cwd, &["b.txt".into()], "add b").unwrap();
    discard(&cwd, &["a.txt".into()]).unwrap();
    assert_eq!(std::fs::read_to_string(p.join("a.txt")).unwrap(), "1\n");
    assert_eq!(changes(&cwd).unwrap()["files"].as_array().unwrap().len(), 0);
    assert!(discard(&cwd, &["../x".into()]).is_err());
}

#[test]
fn blob_at_revisions() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    let run = |a: &[&str]| assert!(git(p, a).unwrap().status.success(), "{a:?}");
    run(&["init", "-q"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    run(&["config", "core.autocrlf", "false"]);
    std::fs::create_dir(p.join("src")).unwrap();
    std::fs::write(p.join("src/a.txt"), "one\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "first"]);
    std::fs::write(p.join("src/a.txt"), "two\n").unwrap();
    std::fs::write(p.join("bin.dat"), [0u8, 1, 2]).unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "second"]);
    let cwd = p.display().to_string();
    let head = git_ok(p, &["rev-parse", "HEAD"]).unwrap().trim().to_string();
    let first = git_ok(p, &["rev-parse", "HEAD^"]).unwrap().trim().to_string();

    assert_eq!(blob(&cwd, "src/a.txt", "HEAD").unwrap()["text"], "two\n");
    assert_eq!(blob(&cwd, "src/a.txt", &format!("{head}^")).unwrap()["text"], "one\n");
    // Windows-style separators are accepted on Windows; elsewhere `\` is part of the file name
    if cfg!(windows) {
        assert_eq!(blob(&cwd, "src\\a.txt", &first).unwrap()["text"], "one\n");
    } else {
        assert_eq!(blob(&cwd, "src\\a.txt", &first).unwrap()["exists"], false);
    }
    // Added in the second commit: missing in its parent; a root commit has no parent at all
    assert_eq!(blob(&cwd, "bin.dat", &format!("{head}^")).unwrap()["exists"], false);
    assert_eq!(blob(&cwd, "src/a.txt", &format!("{first}^")).unwrap()["exists"], false);
    assert_eq!(blob(&cwd, "bin.dat", "HEAD").unwrap()["binary"], true);
    assert!(blob(&cwd, "../x", "HEAD").is_err());
    assert!(blob(&cwd, "src/a.txt", "HEAD; rm").is_err());
    assert!(blob(&cwd, "src/a.txt", "--output=x").is_err());
}

#[test]
fn log_and_show() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    let run = |a: &[&str]| assert!(git(p, a).unwrap().status.success(), "{a:?}");
    run(&["init", "-q"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    let cwd = p.display().to_string();
    // No commits yet: empty history, not an error
    assert_eq!(log(&cwd, 0, 10).unwrap()["commits"].as_array().unwrap().len(), 0);
    std::fs::write(p.join("a.txt"), "1\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "first"]);
    std::fs::write(p.join("a.txt"), "1\n2\n").unwrap();
    std::fs::write(p.join("b.txt"), "b\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "second\n\nbody line"]);

    let l = log(&cwd, 0, 1).unwrap();
    let c = l["commits"].as_array().unwrap();
    assert_eq!(c.len(), 1);
    assert_eq!(c[0]["subject"], "second");
    assert_eq!(l["more"], true);
    let l2 = log(&cwd, 1, 10).unwrap();
    assert_eq!(l2["commits"][0]["subject"], "first");
    assert_eq!(l2["more"], false);

    let head = c[0]["hash"].as_str().unwrap();
    let s = show(&cwd, head, None).unwrap();
    assert_eq!(s["message"], "second\n\nbody line");
    let files = s["files"].as_array().unwrap();
    assert_eq!(files.len(), 2);
    let a = files.iter().find(|f| f["path"] == "a.txt").unwrap();
    assert_eq!((a["status"].as_str(), a["added"].as_u64(), a["deleted"].as_u64()), (Some("M"), Some(1), Some(0)));
    assert!(files.iter().any(|f| f["path"] == "b.txt" && f["status"] == "A"));
    assert!(files.iter().all(|f| f["diff"] == ""));
    let one = show(&cwd, head, Some(&["a.txt".to_string()])).unwrap();
    assert_eq!(one["files"].as_array().unwrap().len(), 1);
    assert!(one["files"][0]["diff"].as_str().unwrap().contains("+2"));

    // First commit: compared with the empty tree
    let first = l2["commits"][0]["short"].as_str().unwrap();
    let s = show(&cwd, first, None).unwrap();
    assert!(s["parent"].is_null());
    assert_eq!(s["files"][0]["status"], "A");

    assert!(show(&cwd, "HEAD; rm", None).is_err());
    assert!(show(&cwd, head, Some(&["../x".to_string()])).is_err());
}

#[test]
fn changes_reports_ignored_paths() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path();
    let run = |a: &[&str]| assert!(git(p, a).unwrap().status.success(), "{a:?}");
    run(&["init", "-q"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    std::fs::write(p.join(".gitignore"), "dist/\nfoo/\nbar/*\n!bar/keep.txt\n*.log\n").unwrap();
    std::fs::create_dir_all(p.join("dist/sub")).unwrap();
    std::fs::write(p.join("dist/sub/out.js"), "console.log(1);\n").unwrap();
    std::fs::create_dir_all(p.join("foo")).unwrap();
    std::fs::write(p.join("foo/tracked.txt"), "ok\n").unwrap();
    std::fs::write(p.join("foo/ignored.txt"), "skip\n").unwrap();
    std::fs::create_dir_all(p.join("bar")).unwrap();
    std::fs::write(p.join("bar/keep.txt"), "keep\n").unwrap();
    std::fs::write(p.join("bar/drop.o"), "drop\n").unwrap();
    std::fs::write(p.join("app.log"), "log\n").unwrap();
    std::fs::write(p.join("tracked.log"), "tracked\n").unwrap();
    run(&["add", ".gitignore"]);
    run(&["add", "-f", "foo/tracked.txt", "tracked.log"]);
    run(&["commit", "-qm", "init"]);

    let cwd = p.display().to_string();
    let res = changes_with(&cwd, false, None).unwrap();
    let files = res["files"].as_array().unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0]["path"], "bar/keep.txt");
    assert!(res["total"].is_null());

    let ignored: Vec<&str> = res["ignored"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect();
    // Whole ignored dir is reported with trailing '/', without descending into it
    assert!(ignored.contains(&"dist/"), "{ignored:?}");
    assert!(!ignored.iter().any(|x| x.starts_with("dist/sub")), "{ignored:?}");
    // Ignored file matching pattern
    assert!(ignored.contains(&"app.log"), "{ignored:?}");
    // Force-tracked file matching .gitignore is not reported as ignored
    assert!(!ignored.contains(&"tracked.log"), "{ignored:?}");
    // Ignored dir containing a tracked file only marks untracked ignored siblings, not the dir itself
    assert!(!ignored.contains(&"foo/"), "{ignored:?}");
    assert!(ignored.contains(&"foo/ignored.txt"), "{ignored:?}");
    // Negated file is in `files`, while non-negated sibling is in `ignored`
    assert!(ignored.contains(&"bar/drop.o"), "{ignored:?}");
    assert!(!ignored.contains(&"bar/keep.txt"), "{ignored:?}");

    // Single-file diff fetch skips ignored collection
    let one = changes_with(&cwd, true, Some(&["bar/keep.txt".to_string()])).unwrap();
    assert!(one["ignored"].as_array().unwrap().is_empty());
}

#[test]
fn worktrees_lists_main_and_added() {
    let d = tempfile::tempdir().unwrap();
    let repo = d.path().join("repo");
    let wt_dir = d.path().join("repo-feat");
    std::fs::create_dir_all(&repo).unwrap();
    let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    std::fs::write(repo.join("a.txt"), "1\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "init"]);
    run(&["worktree", "add", "-b", "feat/x", &wt_dir.to_string_lossy()]);

    let from_main = worktrees(&repo.to_string_lossy()).unwrap();
    let list = from_main["worktrees"].as_array().unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0]["isMain"], true);
    assert_eq!(list[0]["isCurrent"], true);
    assert_eq!(list[0]["branch"], "main");
    assert_eq!(list[1]["isMain"], false);
    assert_eq!(list[1]["isCurrent"], false);
    assert_eq!(list[1]["branch"], "feat/x");

    let from_wt = worktrees(&wt_dir.to_string_lossy()).unwrap();
    let list2 = from_wt["worktrees"].as_array().unwrap();
    assert_eq!(list2[0]["isCurrent"], false);
    assert_eq!(list2[1]["isCurrent"], true);
}

#[test]
fn branches_checkout_push_and_branch_diff() {
    let d = tempfile::tempdir().unwrap();
    let remote = d.path().join("remote.git");
    let repo = d.path().join("repo");
    std::fs::create_dir_all(&remote).unwrap();
    std::fs::create_dir_all(&repo).unwrap();
    assert!(git(&remote, &["init", "--bare", "-q"]).unwrap().status.success());
    let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    run(&["remote", "add", "origin", &remote.to_string_lossy()]);
    std::fs::write(repo.join("base.txt"), "v1\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "init"]);
    let cwd = repo.to_string_lossy().to_string();

    // Push initial main branch
    let p1 = push(&cwd, None, None, true).unwrap();
    assert_eq!(p1["branch"], "main");
    assert_eq!(p1["remote"], "origin");

    // Create and switch to feature branch
    assert!(checkout(&cwd, "--bad", true, None).is_err());
    let co = checkout(&cwd, "feat/demo", true, None).unwrap();
    assert_eq!(co["branch"], "feat/demo");

    let br = branches(&cwd).unwrap();
    assert_eq!(br["current"], "feat/demo");
    assert_eq!(br["defaultBranch"], "main");
    assert_eq!(br["branches"].as_array().unwrap().len(), 2);

    // Committed change + unstaged edit + untracked file
    std::fs::write(repo.join("base.txt"), "v2\n").unwrap();
    run(&["add", "base.txt"]);
    run(&["commit", "-qm", "update base"]);
    std::fs::write(repo.join("extra.txt"), "hello\nworld\n").unwrap();

    let bd = branch_diff(&cwd, None, false, None).unwrap();
    assert_eq!(bd["base"], "main");
    assert!(bd["mergeBase"].as_str().is_some());
    let files = bd["files"].as_array().unwrap();
    assert_eq!(files.len(), 2);
    let base_f = files.iter().find(|f| f["path"] == "base.txt").unwrap();
    assert_eq!((base_f["added"].as_u64(), base_f["deleted"].as_u64()), (Some(1), Some(1)));
    let extra_f = files.iter().find(|f| f["path"] == "extra.txt").unwrap();
    assert_eq!(extra_f["status"], "new");
    assert_eq!((extra_f["added"].as_u64(), extra_f["deleted"].as_u64()), (Some(2), Some(0)));

    let one = branch_diff(&cwd, Some("main"), true, Some(&["base.txt".into()])).unwrap();
    assert_eq!(one["files"].as_array().unwrap().len(), 1);
    assert!(one["files"][0]["diff"].as_str().unwrap().contains("+v2"));

    // Push feature branch
    let p2 = push(&cwd, None, None, true).unwrap();
    assert_eq!(p2["branch"], "feat/demo");
    assert!(branch_diff(&cwd, Some("--bad"), false, None).is_err());
}

#[test]
fn checkpoint_capture_diff_and_preserves_real_index() {
    let d = tempfile::tempdir().unwrap();
    let repo = d.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    run(&["config", "core.autocrlf", "false"]);
    std::fs::write(repo.join("a.txt"), "line1\nline2\n").unwrap();
    std::fs::write(repo.join("staged.txt"), "before\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "init"]);

    // Stage a change in the real .git/index so we verify checkpoints never disturb staged changes
    std::fs::write(repo.join("staged.txt"), "staged-v2\n").unwrap();
    run(&["add", "staged.txt"]);

    let cwd = repo.to_string_lossy().to_string();
    let r_base = "refs/yi/checkpoints/s1/t1-base";
    let r_end = "refs/yi/checkpoints/s1/t1-end";
    let t_base = capture_checkpoint(&cwd, r_base).unwrap().unwrap();

    // Simulate an AI turn editing a.txt and creating an untracked nested file
    std::fs::write(repo.join("a.txt"), "line1\nline2-edited\nline3\n").unwrap();
    std::fs::create_dir_all(repo.join("sub")).unwrap();
    std::fs::write(repo.join("sub/new.txt"), "hello\nworld\n").unwrap();

    let t_end = capture_checkpoint(&cwd, r_end).unwrap().unwrap();
    assert_ne!(t_base, t_end);

    // Real staged index must be untouched
    let cached = git_ok(&repo, &["diff", "--cached", "--name-only"]).unwrap();
    assert_eq!(cached.trim(), "staged.txt");

    // Exact turn diff stats & ref_diff
    let (fc, add, del) = diff_stat_refs(&cwd, r_base, r_end).unwrap();
    assert_eq!((fc, add, del), (2, 4, 1));
    let rd = ref_diff(&cwd, r_base, r_end, true, None).unwrap();
    let files = rd["files"].as_array().unwrap();
    assert_eq!(files.len(), 2);
    let nf = files.iter().find(|f| f["path"] == "sub/new.txt").unwrap();
    assert_eq!(nf["status"], "new");
    assert!(nf["diff"].as_str().unwrap().contains("+hello"));

    // git.blob reads hidden checkpoint refs cleanly
    let b_old = blob(&cwd, "a.txt", r_base).unwrap();
    let b_new = blob(&cwd, "a.txt", r_end).unwrap();
    assert_eq!(b_old["text"], "line1\nline2\n");
    assert_eq!(b_new["text"], "line1\nline2-edited\nline3\n");
    let b_missing = blob(&cwd, "sub/new.txt", r_base).unwrap();
    assert_eq!(b_missing["exists"], false);

    // Cleanup removes all refs for s1
    delete_session_checkpoints(&cwd, "s1");
    assert!(!git(&repo, &["rev-parse", "--verify", "-q", r_base]).unwrap().status.success());
    assert!(!git(&repo, &["rev-parse", "--verify", "-q", r_end]).unwrap().status.success());
}

#[test]
fn branches_includes_remote_and_excludes_remote_head() {
    let d = tempfile::tempdir().unwrap();
    let remote = d.path().join("remote.git");
    let repo = d.path().join("repo");
    std::fs::create_dir_all(&remote).unwrap();
    std::fs::create_dir_all(&repo).unwrap();
    assert!(git(&remote, &["init", "--bare", "-q"]).unwrap().status.success());
    let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    run(&["remote", "add", "origin", &remote.to_string_lossy()]);
    std::fs::write(repo.join("a.txt"), "1\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "init"]);
    let cwd = repo.to_string_lossy().to_string();
    push(&cwd, Some("origin"), Some("main"), true).unwrap();
    run(&["checkout", "-qb", "release/1.0"]);
    push(&cwd, Some("origin"), Some("release/1.0"), true).unwrap();
    run(&["remote", "set-head", "origin", "main"]);

    let br = branches(&cwd).unwrap();
    let remotes: Vec<&str> = br["remoteBranches"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect();
    assert!(remotes.contains(&"origin/main"), "{remotes:?}");
    assert!(remotes.contains(&"origin/release/1.0"), "{remotes:?}");
    assert!(!remotes.contains(&"origin/HEAD"), "{remotes:?}");

    let local_only = branches_with(&cwd, false).unwrap();
    assert!(local_only["remoteBranches"].as_array().unwrap().is_empty());
    let locals: Vec<&str> = local_only["branches"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["name"].as_str())
        .collect();
    assert!(locals.contains(&"main"), "{locals:?}");
    assert!(locals.contains(&"release/1.0"), "{locals:?}");
}

#[test]
fn log_with_searches_subject_author_and_hash() {
    let d = tempfile::tempdir().unwrap();
    let repo = d.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "alice@example.com"]);
    run(&["config", "user.name", "Alice"]);
    std::fs::write(repo.join("a.txt"), "1\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "alpha init"]);
    let first_hash = git_ok(&repo, &["rev-parse", "HEAD"]).unwrap().trim().to_string();

    run(&["config", "user.name", "Bob"]);
    std::fs::write(repo.join("a.txt"), "2\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "keepalive pool suffix"]);

    let cwd = repo.to_string_lossy().to_string();
    let by_subj = log_with(&cwd, 0, 20, Some("KEEPALIVE")).unwrap();
    let c1 = by_subj["commits"].as_array().unwrap();
    assert_eq!(c1.len(), 1);
    assert_eq!(c1[0]["subject"], "keepalive pool suffix");

    let by_author = log_with(&cwd, 0, 20, Some("alice")).unwrap();
    let c2 = by_author["commits"].as_array().unwrap();
    assert_eq!(c2.len(), 1);
    assert_eq!(c2[0]["hash"], first_hash);

    let by_hash = log_with(&cwd, 0, 20, Some(&first_hash[..7])).unwrap();
    let c3 = by_hash["commits"].as_array().unwrap();
    assert_eq!(c3.len(), 1);
    assert_eq!(c3[0]["hash"], first_hash);
}

#[test]
fn review_scope_covers_all_modes_and_safety() {
    let d = tempfile::tempdir().unwrap();
    let repo = d.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    run(&["config", "core.autocrlf", "false"]);

    // c1 (root) on main
    std::fs::write(repo.join("base.txt"), "v1\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "c1 root"]);
    let c1 = git_ok(&repo, &["rev-parse", "HEAD"]).unwrap().trim().to_string();

    // Branch feat from main with commits c2, c3, c4
    run(&["checkout", "-qb", "feat"]);
    std::fs::write(repo.join("f1.txt"), "line1\nline2\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "c2 add f1"]);
    let c2 = git_ok(&repo, &["rev-parse", "HEAD"]).unwrap().trim().to_string();

    std::fs::write(repo.join("f2.txt"), "hello\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "c3 add f2"]);
    let c3 = git_ok(&repo, &["rev-parse", "HEAD"]).unwrap().trim().to_string();

    std::fs::write(repo.join("f1.txt"), "line1\nline2\nline3\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "c4 edit f1"]);
    let c4 = git_ok(&repo, &["rev-parse", "HEAD"]).unwrap().trim().to_string();

    // Second non-HEAD branch other
    run(&["checkout", "-qb", "other", "main"]);
    std::fs::write(repo.join("other.txt"), "o1\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "other c"]);
    run(&["checkout", "-q", "feat"]);

    // Working tree uncommitted changes: staged edit, unstaged edit, untracked text & binary
    std::fs::write(repo.join("base.txt"), "v1-staged\n").unwrap();
    run(&["add", "base.txt"]);
    std::fs::write(repo.join("f2.txt"), "hello-dirty\n").unwrap();
    std::fs::write(repo.join("untracked.txt"), "u1\nu2\n").unwrap();
    std::fs::write(repo.join("bin.dat"), [0u8, 1, 2, 3]).unwrap();

    let cwd = repo.to_string_lossy().to_string();

    // 1. Uncommitted: all vs tracked vs staged
    let u_all = review_scope(&cwd, &json!({ "mode": "uncommitted", "uncommittedFilter": "all" })).unwrap();
    assert_eq!(u_all["counts"], json!({ "all": 4, "tracked": 2, "staged": 1 }));
    let af = u_all["files"].as_array().unwrap();
    assert_eq!(af.len(), 4);
    let bin = af.iter().find(|f| f["path"] == "bin.dat").unwrap();
    assert_eq!(bin["binary"], true);
    assert_eq!(bin["untracked"], true);
    assert_eq!(bin["size"].as_u64(), Some(4));

    let u_tracked = review_scope(&cwd, &json!({ "mode": "uncommitted", "uncommittedFilter": "tracked" })).unwrap();
    assert_eq!(u_tracked["files"].as_array().unwrap().len(), 2);

    let u_staged = review_scope(&cwd, &json!({ "mode": "uncommitted", "uncommittedFilter": "staged" })).unwrap();
    let sf = u_staged["files"].as_array().unwrap();
    assert_eq!(sf.len(), 1);
    assert_eq!(sf[0]["path"], "base.txt");
    assert_eq!(sf[0]["staged"], true);

    // 2. Branch compare: pure (exclude uncommitted), includeUncommitted on HEAD, non-HEAD target
    let b_pure = review_scope(&cwd, &json!({ "mode": "branch", "base": "main", "target": "feat", "includeUncommitted": false })).unwrap();
    assert_eq!(b_pure["targetIsHead"], true);
    assert_eq!(b_pure["includeUncommitted"], false);
    assert_eq!(b_pure["baseRev"], c1);
    assert_eq!(b_pure["endRev"], c4);
    assert_eq!(b_pure["commitCount"], 3);
    let bf_pure: Vec<&str> = b_pure["files"].as_array().unwrap().iter().filter_map(|f| f["path"].as_str()).collect();
    assert_eq!(bf_pure, vec!["f1.txt", "f2.txt"]);

    let b_dirty = review_scope(&cwd, &json!({ "mode": "branch", "base": "main", "target": "feat", "includeUncommitted": true })).unwrap();
    assert_eq!(b_dirty["includeUncommitted"], true);
    assert!(b_dirty["endRev"].is_null());
    let bf_dirty: Vec<&str> = b_dirty["files"].as_array().unwrap().iter().filter_map(|f| f["path"].as_str()).collect();
    assert_eq!(bf_dirty, vec!["base.txt", "bin.dat", "f1.txt", "f2.txt", "untracked.txt"]);

    // Non-HEAD target ignores includeUncommitted
    let b_other = review_scope(&cwd, &json!({ "mode": "branch", "base": "main", "target": "other", "includeUncommitted": true })).unwrap();
    assert_eq!(b_other["targetIsHead"], false);
    assert_eq!(b_other["includeUncommitted"], false);
    let bf_other: Vec<&str> = b_other["files"].as_array().unwrap().iter().filter_map(|f| f["path"].as_str()).collect();
    assert_eq!(bf_other, vec!["other.txt"]);

    // 3. Commits: root commit, contiguous chain, non-contiguous, invalid
    let cm_root = review_scope(&cwd, &json!({ "mode": "commits", "commits": [c1] })).unwrap();
    assert_eq!(cm_root["contiguous"], true);
    assert_eq!(cm_root["files"].as_array().unwrap()[0]["path"], "base.txt");

    let cm_contig = review_scope(&cwd, &json!({ "mode": "commits", "commits": [c4, c3] })).unwrap();
    assert_eq!(cm_contig["contiguous"], true);
    assert_eq!(cm_contig["baseRev"], c2);
    assert_eq!(cm_contig["endRev"], c4);
    let cf_contig: Vec<&str> = cm_contig["files"].as_array().unwrap().iter().filter_map(|f| f["path"].as_str()).collect();
    assert_eq!(cf_contig, vec!["f1.txt", "f2.txt"]);

    let cm_gap = review_scope(&cwd, &json!({ "mode": "commits", "commits": [c4, c2] })).unwrap();
    assert_eq!(cm_gap["contiguous"], false);
    assert!(cm_gap["baseRev"].is_null());
    let f1 = cm_gap["files"].as_array().unwrap().iter().find(|f| f["path"] == "f1.txt").unwrap();
    assert_eq!(f1["status"], "A");
    assert_eq!(f1["added"], 3);

    let cm_bad = review_scope(&cwd, &json!({ "mode": "commits", "commits": ["deadbeef9999"] })).unwrap();
    assert!(cm_bad["error"].as_str().is_some());

    // 4. Range: A..B, A...B, single ref, diff=true with paths, injection safety
    let r_dot2 = review_scope(&cwd, &json!({ "mode": "range", "range": format!("{c2}..{c4}"), "diff": true, "paths": ["f1.txt"] })).unwrap();
    assert_eq!(r_dot2["baseRev"], c2);
    assert_eq!(r_dot2["endRev"], c4);
    assert_eq!(r_dot2["commitCount"], 2);
    assert_eq!(r_dot2["files"].as_array().unwrap().len(), 1);
    assert!(r_dot2["files"][0]["diff"].as_str().unwrap().contains("+line3"));

    let r_dot3 = review_scope(&cwd, &json!({ "mode": "range", "range": "main...other" })).unwrap();
    assert_eq!(r_dot3["baseRev"], c1);
    assert_eq!(r_dot3["files"].as_array().unwrap()[0]["path"], "other.txt");

    let r_single = review_scope(&cwd, &json!({ "mode": "range", "range": &c3 })).unwrap();
    assert_eq!(r_single["baseRev"], c2);
    assert_eq!(r_single["endRev"], c3);

    let r_bad1 = review_scope(&cwd, &json!({ "mode": "range", "range": "--output=evil" })).unwrap();
    assert!(r_bad1["error"].as_str().is_some());
    let r_bad2 = review_scope(&cwd, &json!({ "mode": "range", "range": "HEAD; rm -rf" })).unwrap();
    assert!(r_bad2["error"].as_str().is_some());
}

#[test]
fn diff_header_parsing_and_capped_line_reads() {
    assert_eq!(parse_diff_git_header("diff --git a/src/x.rs b/src/x.rs\n").as_deref(), Some("src/x.rs"));
    assert_eq!(parse_diff_git_header("diff --git a/with space.txt b/with space.txt\r\n").as_deref(), Some("with space.txt"));
    assert_eq!(parse_diff_git_header("diff --git a/dir/foo b/bar.txt b/dir/foo b/bar.txt\n").as_deref(), Some("dir/foo b/bar.txt"));
    assert_eq!(
        parse_diff_git_header("diff --git \"a/\\344\\270\\255.txt\" \"b/\\344\\270\\255.txt\"\n").as_deref(),
        Some("中.txt")
    );
    assert_eq!(parse_diff_git_header("diff --git \"a/q\\\"t\\tx\" \"b/q\\\"t\\tx\"\n").as_deref(), Some("q\"t\tx"));
    assert_eq!(parse_diff_git_header("diff --git a/one b/two\n"), None);
    assert_eq!(parse_diff_git_header("index 123..456 100644\n"), None);

    let data = b"short\nthis line is far too long\nok\nunterminated";
    let mut r = std::io::BufReader::with_capacity(4, &data[..]);
    let mut buf = Vec::new();
    assert_eq!(read_line_capped(&mut r, &mut buf, 10).unwrap(), (6, false));
    assert_eq!(buf, b"short\n");
    let (n, truncated) = read_line_capped(&mut r, &mut buf, 10).unwrap();
    assert!(truncated && n == 26 && buf.is_empty());
    assert_eq!(read_line_capped(&mut r, &mut buf, 10).unwrap(), (3, false));
    assert_eq!(buf, b"ok\n");
    assert_eq!(read_line_capped(&mut r, &mut buf, 20).unwrap(), (12, false));
    assert_eq!(buf, b"unterminated");
    assert_eq!(read_line_capped(&mut r, &mut buf, 20).unwrap().0, 0);
}

#[test]
fn review_scope_batched_diff_handles_special_paths_and_oversized_files() {
    let d = tempfile::tempdir().unwrap();
    let repo = d.path().join("repo");
    std::fs::create_dir_all(repo.join("dir/foo b")).unwrap();
    let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    run(&["config", "core.autocrlf", "false"]);
    let names = ["plain.txt", "with space.txt", "dir/foo b/bar.txt", "中文.txt", "big.txt"];
    for n in names {
        std::fs::write(repo.join(n), "orig\n").unwrap();
    }
    std::fs::write(repo.join("bin.dat"), [0u8, 1, 2]).unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "c1"]);
    let c1 = git_ok(&repo, &["rev-parse", "HEAD"]).unwrap().trim().to_string();

    for (i, n) in names.iter().enumerate() {
        if *n != "big.txt" {
            std::fs::write(repo.join(n), format!("orig\nadded_{i}\n")).unwrap();
        }
    }
    // Over DIFF_MAX of diff text but few enough lines to go through the streaming batch.
    let big: String = (0..3000).map(|i| format!("{i:04} {}\n", "x".repeat(95))).collect();
    assert!(big.len() > DIFF_MAX);
    std::fs::write(repo.join("big.txt"), &big).unwrap();
    std::fs::write(repo.join("bin.dat"), [0u8, 9, 9, 9]).unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "c2"]);
    let c2 = git_ok(&repo, &["rev-parse", "HEAD"]).unwrap().trim().to_string();

    std::fs::write(repo.join("plain.txt"), "orig\nadded_0\nc3_line\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "c3"]);
    let c3 = git_ok(&repo, &["rev-parse", "HEAD"]).unwrap().trim().to_string();

    let cwd = repo.to_string_lossy().to_string();
    let find = |res: &Value, p: &str| res["files"].as_array().unwrap().iter().find(|f| f["path"] == p).cloned();

    // Range between two revisions: every file comes out of one batched `git diff`.
    let rng = review_scope(&cwd, &json!({ "mode": "range", "range": format!("{c1}..{c2}"), "diff": true })).unwrap();
    assert_eq!(rng["files"].as_array().unwrap().len(), 6, "{rng}");
    for (i, n) in names.iter().enumerate() {
        let f = find(&rng, n).unwrap_or_else(|| panic!("missing {n}: {rng}"));
        let diff = f["diff"].as_str().unwrap();
        if *n == "big.txt" {
            assert!(diff.is_empty(), "oversized diff must be omitted");
            assert_eq!(f["added"], 3000);
        } else {
            assert!(diff.contains(&format!("+added_{i}")), "{n}: {diff}");
            assert!(!diff.contains("+0001 "), "{n} must not swallow big.txt: {diff}");
        }
    }
    assert_eq!(find(&rng, "bin.dat").unwrap()["binary"], true);

    // A `paths` filter pushes down to git and only returns the requested files.
    let sel = review_scope(
        &cwd,
        &json!({ "mode": "range", "range": format!("{c1}..{c2}"), "diff": true, "paths": ["中文.txt", "dir/foo b/bar.txt"] }),
    )
    .unwrap();
    let mut sel_paths: Vec<&str> = sel["files"].as_array().unwrap().iter().filter_map(|f| f["path"].as_str()).collect();
    sel_paths.sort();
    assert_eq!(sel_paths, vec!["dir/foo b/bar.txt", "中文.txt"]);
    assert!(find(&sel, "中文.txt").unwrap()["diff"].as_str().unwrap().contains("+added_3"));
    let empty = review_scope(&cwd, &json!({ "mode": "range", "range": format!("{c1}..{c2}"), "diff": true, "paths": [] })).unwrap();
    assert!(empty["files"].as_array().unwrap().is_empty());

    // Non-contiguous commits with diffs.
    let gap = review_scope(&cwd, &json!({ "mode": "commits", "commits": [c3, c1], "diff": true })).unwrap();
    assert_eq!(gap["contiguous"], false);
    let plain = find(&gap, "plain.txt").unwrap();
    assert!(plain["diff"].as_str().unwrap().contains("+c3_line"), "{gap}");

    // Uncommitted: tracked edits batched, untracked read once, `paths` filter respected.
    std::fs::write(repo.join("with space.txt"), "orig\nadded_1\ndirty\n").unwrap();
    std::fs::write(repo.join("dir/foo b/bar.txt"), "orig\nadded_2\ndirty2\n").unwrap();
    std::fs::write(repo.join("new file.txt"), "n1\nn2\n").unwrap();
    let unc = review_scope(&cwd, &json!({ "mode": "uncommitted", "diff": true })).unwrap();
    assert_eq!(unc["files"].as_array().unwrap().len(), 3, "{unc}");
    assert!(find(&unc, "with space.txt").unwrap()["diff"].as_str().unwrap().contains("+dirty"));
    assert!(find(&unc, "dir/foo b/bar.txt").unwrap()["diff"].as_str().unwrap().contains("+dirty2"));
    let nf = find(&unc, "new file.txt").unwrap();
    assert_eq!(nf["added"], 2);
    assert!(nf["diff"].as_str().unwrap().contains("+n2"));

    let unc_sel = review_scope(&cwd, &json!({ "mode": "uncommitted", "diff": true, "paths": ["new file.txt", "with space.txt"] })).unwrap();
    let mut us: Vec<&str> = unc_sel["files"].as_array().unwrap().iter().filter_map(|f| f["path"].as_str()).collect();
    us.sort();
    assert_eq!(us, vec!["new file.txt", "with space.txt"]);
    let unc_empty = review_scope(&cwd, &json!({ "mode": "uncommitted", "diff": true, "paths": [] })).unwrap();
    assert!(unc_empty["files"].as_array().unwrap().is_empty());

    // Branch compare including uncommitted changes.
    run(&["checkout", "-qb", "feat", &c2]);
    std::fs::write(repo.join("plain.txt"), "orig\nadded_0\nfeat_line\n").unwrap();
    run(&["commit", "-qam", "feat"]);
    std::fs::write(repo.join("with space.txt"), "orig\nadded_1\nfeat_dirty\n").unwrap();
    let br = review_scope(&cwd, &json!({ "mode": "branch", "base": c2, "target": "feat", "includeUncommitted": true, "diff": true })).unwrap();
    assert!(find(&br, "plain.txt").unwrap()["diff"].as_str().unwrap().contains("+feat_line"), "{br}");
    assert!(find(&br, "with space.txt").unwrap()["diff"].as_str().unwrap().contains("+feat_dirty"), "{br}");
    assert!(find(&br, "new file.txt").unwrap()["diff"].as_str().unwrap().contains("+n1"), "{br}");
}

#[test]
fn branch_lifecycle_fetch_pull_merge_rebase_and_worktree_prune() {
    let d = tempfile::tempdir().unwrap();
    let remote_bare = d.path().join("remote.git");
    let repo = d.path().join("repo");
    let wt_root = d.path().join("wt-root");
    std::fs::create_dir_all(&remote_bare).unwrap();
    std::fs::create_dir_all(&repo).unwrap();

    let run = |dir: &Path, a: &[&str]| assert!(git(dir, a).unwrap().status.success(), "{dir:?} {a:?}");
    run(&remote_bare, &["init", "--bare", "-q", "-b", "main"]);

    run(&repo, &["init", "-q", "-b", "main"]);
    run(&repo, &["config", "user.email", "t@t"]);
    run(&repo, &["config", "user.name", "t"]);
    run(&repo, &["config", "core.autocrlf", "false"]);
    std::fs::write(repo.join("base.txt"), "v1\n").unwrap();
    run(&repo, &["add", "."]);
    run(&repo, &["commit", "-qm", "init"]);
    run(&repo, &["remote", "add", "origin", &remote_bare.to_string_lossy()]);
    run(&repo, &["push", "-u", "origin", "main"]);

    // Create a second clone to push an upstream commit onto origin/main
    let clone2 = d.path().join("clone2");
    run(d.path(), &["clone", "-q", &remote_bare.to_string_lossy(), &clone2.to_string_lossy()]);
    run(&clone2, &["config", "user.email", "t2@t"]);
    run(&clone2, &["config", "user.name", "t2"]);
    std::fs::write(clone2.join("remote.txt"), "from remote\n").unwrap();
    run(&clone2, &["add", "."]);
    run(&clone2, &["commit", "-qm", "remote commit"]);
    run(&clone2, &["push", "-q", "origin", "main"]);

    let cwd = repo.to_string_lossy().to_string();

    // 1. fetch & pull
    fetch(&cwd, None, true).unwrap();
    let wt_before_pull = worktrees_with(&cwd, true).unwrap();
    assert_eq!(wt_before_pull["defaultBranch"], "main");
    assert_eq!(wt_before_pull["worktrees"][0]["behind"].as_u64(), Some(1));
    pull(&cwd, false).unwrap();
    assert!(repo.join("remote.txt").exists());

    // 2. worktree_add_with (new branch + existing branch), details, merge back to main, prune
    let added1 = worktree_add_with(&wt_root, &cwd, "feat-a", Some("feat/a"), Some("main"), false, false).unwrap();
    let wt_a = added1["path"].as_str().unwrap().to_string();
    std::fs::write(Path::new(&wt_a).join("a.txt"), "feature a\n").unwrap();
    run(Path::new(&wt_a), &["add", "."]);
    run(Path::new(&wt_a), &["commit", "-qm", "feat a"]);

    let added2 = worktree_add_with(&wt_root, &cwd, "feat-dirty", Some("feat/dirty"), Some("main"), false, false).unwrap();
    let wt_dirty = added2["path"].as_str().unwrap().to_string();
    std::fs::write(Path::new(&wt_dirty).join("dirty.txt"), "wip\n").unwrap();

    let det = worktrees_with(&cwd, true).unwrap();
    let list = det["worktrees"].as_array().unwrap();
    let info_a = list.iter().find(|w| w["branch"] == "feat/a").unwrap();
    assert_eq!(info_a["dirtyCount"], 0);
    assert_eq!(info_a["merged"], false);
    assert_eq!(info_a["aheadBase"], 1);
    let info_dirty = list.iter().find(|w| w["branch"] == "feat/dirty").unwrap();
    assert_eq!(info_dirty["dirtyCount"], 1);

    // Merge feat/a back into main while calling from inside wt_a!
    merge(&wt_a, "feat/a", Some("main"), false, None).unwrap();
    assert!(repo.join("a.txt").exists());
    let det_after = worktrees_with(&cwd, true).unwrap();
    let info_a2 = det_after["worktrees"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["branch"] == "feat/a")
        .unwrap();
    assert_eq!(info_a2["merged"], true);

    // worktree_prune should remove clean merged wt_a and skip dirty wt_dirty
    let pruned = worktree_prune(&cwd, None, true).unwrap();
    assert_eq!(pruned["removed"].as_array().unwrap().len(), 1);
    assert!(!Path::new(&wt_a).exists());
    assert!(Path::new(&wt_dirty).exists());
    assert!(git_ok(&repo, &["branch", "--list", "feat/a"]).unwrap().trim().is_empty());

    // Cannot remove main; can remove dirty worktree with force
    assert!(worktree_remove_in_repo(&cwd, &cwd, true, false).is_err());
    worktree_remove_in_repo(&cwd, &wt_dirty, true, true).unwrap();
    assert!(!Path::new(&wt_dirty).exists());

    // 3. Rebase, squash merge, conflict abort, branch rename & delete
    checkout(&cwd, "feat/squash", true, Some("main")).unwrap();
    std::fs::write(repo.join("sq.txt"), "s1\n").unwrap();
    run(&repo, &["add", "."]);
    run(&repo, &["commit", "-qm", "sq 1"]);
    std::fs::write(repo.join("sq.txt"), "s2\n").unwrap();
    run(&repo, &["add", "."]);
    run(&repo, &["commit", "-qm", "sq 2"]);

    // Advance main while feat/squash is branched off earlier commit
    checkout(&cwd, "main", false, None).unwrap();
    std::fs::write(repo.join("main2.txt"), "m2\n").unwrap();
    run(&repo, &["add", "."]);
    run(&repo, &["commit", "-qm", "main advance"]);

    // Rebase feat/squash onto main
    checkout(&cwd, "feat/squash", false, None).unwrap();
    rebase(&cwd, "main").unwrap();
    assert!(repo.join("main2.txt").exists());

    // Squash merge feat/squash back into main
    merge(&cwd, "feat/squash", Some("main"), true, Some("feat: squashed")).unwrap();
    checkout(&cwd, "main", false, None).unwrap();
    assert!(repo.join("sq.txt").exists());
    assert_eq!(std::fs::read_to_string(repo.join("sq.txt")).unwrap(), "s2\n");

    // Conflict test for merge + squash merge + rebase (must abort cleanly)
    checkout(&cwd, "conflict-b", true, Some("main")).unwrap();
    std::fs::write(repo.join("base.txt"), "branch-b\n").unwrap();
    run(&repo, &["add", "."]);
    run(&repo, &["commit", "-qm", "edit base on b"]);
    checkout(&cwd, "main", false, None).unwrap();
    std::fs::write(repo.join("base.txt"), "main-edit\n").unwrap();
    run(&repo, &["add", "."]);
    run(&repo, &["commit", "-qm", "edit base on main"]);

    assert!(merge(&cwd, "conflict-b", None, false, None).is_err());
    assert!(git_ok(&repo, &["status", "--porcelain"]).unwrap().trim().is_empty());
    assert!(merge(&cwd, "conflict-b", None, true, None).is_err());
    assert!(git_ok(&repo, &["status", "--porcelain"]).unwrap().trim().is_empty());

    checkout(&cwd, "conflict-b", false, None).unwrap();
    assert!(rebase(&cwd, "main").is_err());
    assert!(git_ok(&repo, &["status", "--porcelain"]).unwrap().trim().is_empty());

    // Open existing branch in worktree & verify branch_delete refuses occupied branch
    checkout(&cwd, "main", false, None).unwrap();
    let existing_wt = worktree_add_with(&wt_root, &cwd, "cb-wt", Some("conflict-b"), None, true, false).unwrap();
    let cb_path = existing_wt["path"].as_str().unwrap().to_string();
    assert!(branch_delete(&cwd, "conflict-b", true).is_err());
    worktree_remove_in_repo(&cwd, &cb_path, false, false).unwrap();

    // Rename & delete (-d fails on unmerged, -D succeeds)
    let renamed = rename_branch(&cwd, Some("conflict-b"), "conflict-renamed", false).unwrap();
    assert_eq!(renamed["oldBranch"], "conflict-b");
    assert_eq!(renamed["branch"], "conflict-renamed");
    assert!(branch_delete(&cwd, "conflict-renamed", false).is_err());
    branch_delete(&cwd, "conflict-renamed", true).unwrap();

    // Clean checkout of remote tracking branch
    checkout(&cwd, "origin/main", false, None).unwrap();
}

#[test]
fn worktree_env_skips_unignored_env_on_target_branch_and_symlinks() {
    let d = tempfile::tempdir().unwrap();
    let repo = d.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let run = |dir: &Path, a: &[&str]| assert!(git(dir, a).unwrap().status.success(), "{a:?}");
    run(&repo, &["init", "-q", "-b", "legacy"]);
    run(&repo, &["config", "user.email", "t@t"]);
    run(&repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("README.md"), "legacy\n").unwrap();
    run(&repo, &["add", "."]);
    run(&repo, &["commit", "-qm", "legacy"]);

    run(&repo, &["checkout", "-qb", "main"]);
    std::fs::write(repo.join(".gitignore"), ".env*\n").unwrap();
    run(&repo, &["add", "."]);
    run(&repo, &["commit", "-qm", "ignore env"]);

    std::fs::write(repo.join(".env.local"), "SECRET=123\n").unwrap();
    let wt_root = d.path().join("wt");
    let main_cwd = repo.to_string_lossy().to_string();
    // Target branch `legacy` does not ignore .env.local, so prepare_worktree_env must skip it.
    let (wt_path, _) = worktree_add_session(&wt_root, &main_cwd, "leg", None, None, Some("legacy"), false).unwrap();
    assert!(!Path::new(&wt_path).join(".env.local").exists());
    assert!(git_ok(Path::new(&wt_path), &["status", "--porcelain"]).unwrap().trim().is_empty());

    #[cfg(unix)]
    {
        let outside = d.path().join("outside-target");
        std::fs::create_dir_all(&outside).unwrap();
        let sub_wt = wt_root.join("sym-wt");
        std::fs::create_dir_all(&sub_wt).unwrap();
        std::os::unix::fs::symlink(&outside, sub_wt.join("sub")).unwrap();
        std::os::unix::fs::symlink(outside.join("leak.env"), sub_wt.join(".env.local")).unwrap();
        let sub_canon = sub_wt.canonicalize().unwrap();
        assert!(safe_worktree_dest(&sub_wt, &sub_canon, "sub/.env.local").is_none());
        assert!(safe_worktree_dest(&sub_wt, &sub_canon, ".env.local").is_none());
    }
}

#[cfg(unix)]
#[test]
fn untracked_diff_does_not_follow_symlinks_outside_repo() {
    let d = tempfile::tempdir().unwrap();
    let outside = d.path().join("outside-secret.txt");
    std::fs::write(&outside, "TOP_SECRET_VALUE\n").unwrap();

    let repo = d.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let run = |dir: &Path, a: &[&str]| assert!(git(dir, a).unwrap().status.success(), "{a:?}");
    run(&repo, &["init", "-q", "-b", "main"]);
    run(&repo, &["config", "user.email", "t@t"]);
    run(&repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("base.txt"), "base\n").unwrap();
    run(&repo, &["add", "."]);
    run(&repo, &["commit", "-qm", "init"]);

    std::os::unix::fs::symlink(&outside, repo.join("leak.txt")).unwrap();
    let cwd = repo.to_string_lossy().to_string();

    let ch = changes_with(&cwd, true, None).unwrap();
    let leak_ch = ch["files"].as_array().unwrap().iter().find(|f| f["path"] == "leak.txt").unwrap();
    let ch_diff = leak_ch["diff"].as_str().unwrap();
    assert!(!ch_diff.contains("TOP_SECRET_VALUE"), "{ch_diff}");
    assert!(ch_diff.contains("outside-secret.txt"), "{ch_diff}");

    let bd = branch_diff(&cwd, Some("main"), true, None).unwrap();
    let leak_bd = bd["files"].as_array().unwrap().iter().find(|f| f["path"] == "leak.txt").unwrap();
    assert!(!leak_bd["diff"].as_str().unwrap().contains("TOP_SECRET_VALUE"));

    let rs = review_scope(&cwd, &json!({"mode": "uncommitted", "diff": true})).unwrap();
    let leak_rs = rs["files"].as_array().unwrap().iter().find(|f| f["path"] == "leak.txt").unwrap();
    assert!(!leak_rs["diff"].as_str().unwrap().contains("TOP_SECRET_VALUE"));
    assert!(leak_rs["diff"].as_str().unwrap().contains("outside-secret.txt"));
}

#[test]
fn staged_rename_preserves_old_path_and_commits_and_discards_cleanly() {
    let d = tempfile::tempdir().unwrap();
    let repo = d.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let run = |dir: &Path, a: &[&str]| assert!(git(dir, a).unwrap().status.success(), "{a:?}");
    run(&repo, &["init", "-q", "-b", "main"]);
    run(&repo, &["config", "user.email", "t@t"]);
    run(&repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("old.txt"), "line1\nline2\n").unwrap();
    run(&repo, &["add", "."]);
    run(&repo, &["commit", "-qm", "init"]);

    run(&repo, &["mv", "old.txt", "new.txt"]);
    let cwd = repo.to_string_lossy().to_string();

    let ch = changes_with(&cwd, true, None).unwrap();
    let item = ch["files"].as_array().unwrap().iter().find(|f| f["path"] == "new.txt").unwrap();
    assert_eq!(item["oldPath"], "old.txt");
    assert!(item["diff"].as_str().unwrap().contains("rename from old.txt"), "{}", item["diff"]);

    let rs = review_scope(&cwd, &json!({"mode": "uncommitted", "diff": true})).unwrap();
    let ritem = rs["files"].as_array().unwrap().iter().find(|f| f["path"] == "new.txt").unwrap();
    assert_eq!(ritem["oldPath"], "old.txt");

    // Discard with both new and old paths restores working tree cleanly
    discard(&cwd, &["new.txt".into(), "old.txt".into()]).unwrap();
    assert!(repo.join("old.txt").exists() && !repo.join("new.txt").exists());
    assert!(git_ok(&repo, &["status", "--porcelain"]).unwrap().trim().is_empty());

    // Rename again with another unrelated staged change and commit only the rename pair
    std::fs::write(repo.join("other.txt"), "stay-staged\n").unwrap();
    run(&repo, &["add", "other.txt"]);
    run(&repo, &["mv", "old.txt", "new.txt"]);
    commit(&cwd, &["new.txt".into(), "old.txt".into()], "rename old to new").unwrap();
    let remain = git_ok(&repo, &["status", "--porcelain"]).unwrap();
    assert_eq!(remain.trim(), "A  other.txt");
    assert!(!repo.join("old.txt").exists() && repo.join("new.txt").exists());
}

#[test]
fn discard_batch_and_prune_empty_dirs() {
    let d = tempfile::tempdir().unwrap();
    let repo = d.path().join("repo");
    std::fs::create_dir_all(repo.join("keep_dir")).unwrap();
    let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    run(&["config", "core.autocrlf", "false"]);
    std::fs::write(repo.join("mod.txt"), "v1\n").unwrap();
    std::fs::write(repo.join("staged_mod.txt"), "s1\n").unwrap();
    std::fs::write(repo.join("staged_del.txt"), "bye\n").unwrap();
    std::fs::write(repo.join("old_ren.txt"), "ren\n").unwrap();
    std::fs::write(repo.join("keep_dir/tracked.txt"), "stay\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "init"]);

    // Create every kind of uncommitted change
    std::fs::write(repo.join("mod.txt"), "v2\n").unwrap();
    std::fs::write(repo.join("staged_mod.txt"), "s2\n").unwrap();
    run(&["add", "staged_mod.txt"]);
    run(&["rm", "-q", "staged_del.txt"]);
    run(&["mv", "old_ren.txt", "new_ren.txt"]);
    std::fs::write(repo.join("staged_new_edited.txt"), "index\n").unwrap();
    run(&["add", "staged_new_edited.txt"]);
    std::fs::write(repo.join("staged_new_edited.txt"), "worktree\n").unwrap();

    std::fs::create_dir_all(repo.join(".tmp-shots/sub")).unwrap();
    std::fs::write(repo.join(".tmp-shots/sub/a.png"), "a").unwrap();
    std::fs::write(repo.join(".tmp-shots/sub/b.png"), "b").unwrap();

    std::fs::create_dir_all(repo.join("partial")).unwrap();
    std::fs::write(repo.join("partial/keep.txt"), "keep").unwrap();
    std::fs::write(repo.join("partial/drop.txt"), "drop").unwrap();

    std::fs::write(repo.join("keep_dir/untracked.txt"), "u").unwrap();

    let cwd = repo.to_string_lossy().to_string();
    assert!(discard(&cwd, &[".git/config".into()]).is_err());
    assert!(discard(&cwd, &["../escape".into()]).is_err());

    discard(
        &cwd,
        &[
            "mod.txt".into(),
            "staged_mod.txt".into(),
            "staged_del.txt".into(),
            "new_ren.txt".into(),
            "old_ren.txt".into(),
            "staged_new_edited.txt".into(),
            ".tmp-shots/sub/a.png".into(),
            ".tmp-shots/sub/b.png".into(),
            "partial/drop.txt".into(),
            "keep_dir/untracked.txt".into(),
        ],
    )
    .unwrap();

    assert_eq!(std::fs::read_to_string(repo.join("mod.txt")).unwrap(), "v1\n");
    assert_eq!(std::fs::read_to_string(repo.join("staged_mod.txt")).unwrap(), "s1\n");
    assert_eq!(std::fs::read_to_string(repo.join("staged_del.txt")).unwrap(), "bye\n");
    assert_eq!(std::fs::read_to_string(repo.join("old_ren.txt")).unwrap(), "ren\n");
    assert!(!repo.join("new_ren.txt").exists());
    assert!(!repo.join("staged_new_edited.txt").exists());
    assert!(!repo.join(".tmp-shots/sub").exists());
    assert!(!repo.join(".tmp-shots").exists());
    assert!(repo.join("partial/keep.txt").exists() && !repo.join("partial/drop.txt").exists());
    assert!(repo.join("keep_dir/tracked.txt").exists() && !repo.join("keep_dir/untracked.txt").exists());
    assert_eq!(git_ok(&repo, &["status", "--porcelain"]).unwrap().trim(), "?? partial/");
}

#[test]
fn discard_unborn_head() {
    let d = tempfile::tempdir().unwrap();
    let repo = d.path().join("repo");
    std::fs::create_dir_all(repo.join("nested/dir")).unwrap();
    let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
    run(&["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("nested/dir/staged.txt"), "staged\n").unwrap();
    run(&["add", "nested/dir/staged.txt"]);
    std::fs::write(repo.join("nested/dir/untracked.txt"), "untracked\n").unwrap();

    let cwd = repo.to_string_lossy().to_string();
    discard(&cwd, &["nested/dir/staged.txt".into(), "nested/dir/untracked.txt".into()]).unwrap();
    assert!(!repo.join("nested").exists());
    assert!(git_ok(&repo, &["status", "--porcelain"]).unwrap().trim().is_empty());
}

#[test]
fn only_pathspec_filters_changes_branch_ref_and_show() {
    let d = tempfile::tempdir().unwrap();
    let repo = d.path().join("repo");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    let run = |dir: &Path, a: &[&str]| assert!(git(dir, a).unwrap().status.success(), "{a:?}");
    run(&repo, &["init", "-q", "-b", "main"]);
    run(&repo, &["config", "user.email", "t@t"]);
    run(&repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("src/a.txt"), "a1\n").unwrap();
    std::fs::write(repo.join("src/b.txt"), "b1\n").unwrap();
    run(&repo, &["add", "."]);
    run(&repo, &["commit", "-qm", "init"]);

    run(&repo, &["checkout", "-qb", "feat"]);
    std::fs::write(repo.join("src/a.txt"), "a1\na2\n").unwrap();
    std::fs::write(repo.join("src/b.txt"), "b1\nb2\n").unwrap();
    run(&repo, &["add", "."]);
    run(&repo, &["commit", "-qm", "feat changes"]);
    let hash = git_ok(&repo, &["rev-parse", "HEAD"]).unwrap().trim().to_string();

    std::fs::write(repo.join("src/a.txt"), "a1\na2\na3\n").unwrap();
    std::fs::write(repo.join("src/b.txt"), "b1\nb2\nb3\n").unwrap();
    std::fs::write(repo.join("src/new.txt"), "hello\n").unwrap();

    let cwd = repo.to_string_lossy().to_string();
    assert_eq!(detect_default_branch(&repo).as_deref(), Some("main"));

    let ch_empty = changes_with(&cwd, true, Some(&[])).unwrap();
    assert_eq!(ch_empty["files"].as_array().unwrap().len(), 0);

    let ch_one = changes_with(&cwd, true, Some(&["src/new.txt".into()])).unwrap();
    let ch_files = ch_one["files"].as_array().unwrap();
    assert_eq!(ch_files.len(), 1);
    assert_eq!(ch_files[0]["path"], "src/new.txt");
    assert!(ch_files[0]["diff"].as_str().unwrap().contains("+hello"));

    let bd_one = branch_diff(&cwd, Some("main"), true, Some(&["src/a.txt".into()])).unwrap();
    let bd_files = bd_one["files"].as_array().unwrap();
    assert_eq!(bd_files.len(), 1);
    assert_eq!(bd_files[0]["path"], "src/a.txt");
    assert!(bd_files[0]["diff"].as_str().unwrap().contains("+a3"));

    let bd_empty = branch_diff(&cwd, Some("main"), true, Some(&[])).unwrap();
    assert!(bd_empty["files"].as_array().unwrap().is_empty());

    let sh_one = show(&cwd, &hash, Some(&["src/b.txt".into()])).unwrap();
    let sh_files = sh_one["files"].as_array().unwrap();
    assert_eq!(sh_files.len(), 1);
    assert_eq!(sh_files[0]["path"], "src/b.txt");
    assert!(sh_files[0]["diff"].as_str().unwrap().contains("+b2"));

    let sh_empty = show(&cwd, &hash, Some(&[])).unwrap();
    assert!(sh_empty["files"].as_array().unwrap().is_empty());
}

#[test]
fn leading_dash_and_glob_like_filenames_work_across_git_ops() {
    let d = tempfile::tempdir().unwrap();
    let repo = d.path().join("repo");
    std::fs::create_dir_all(repo.join("dir")).unwrap();
    let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    run(&["config", "core.autocrlf", "false"]);
    std::fs::write(repo.join("-draft.txt"), "v1\n").unwrap();
    std::fs::write(repo.join("dir/[id].txt"), "glob-like v1\n").unwrap();
    std::fs::write(repo.join("dir/i.txt"), "sibling v1\n").unwrap();
    let lit_dash = literal_pathspec("-draft.txt");
    let lit_bracket = literal_pathspec("dir/[id].txt");
    run(&["add", "--", &lit_dash, &lit_bracket, "dir/i.txt"]);
    run(&["commit", "-qm", "init special filenames"]);

    run(&["checkout", "-qb", "feat"]);
    std::fs::write(repo.join("-draft.txt"), "v2\n").unwrap();
    std::fs::write(repo.join("dir/[id].txt"), "glob-like v2\n").unwrap();
    run(&["add", "--", &lit_dash, &lit_bracket]);
    run(&["commit", "-qm", "feat update"]);
    let hash = git_ok(&repo, &["rev-parse", "HEAD"]).unwrap().trim().to_string();

    std::fs::write(repo.join("-draft.txt"), "v3\n").unwrap();
    std::fs::write(repo.join("-new.txt"), "new dash\n").unwrap();

    let cwd = repo.to_string_lossy().to_string();
    assert!(check_paths(&["".into()]).is_err());
    assert!(check_paths(&["/etc/passwd".into()]).is_err());
    assert!(check_paths(&["\\abs".into()]).is_err());
    assert!(check_paths(&["../escape".into()]).is_err());
    assert!(check_paths(&["a/../b".into()]).is_err());

    let ch_dash = changes_with(&cwd, true, Some(&["-draft.txt".into()])).unwrap();
    let ch_dash_files = ch_dash["files"].as_array().unwrap();
    assert_eq!(ch_dash_files.len(), 1);
    assert_eq!(ch_dash_files[0]["path"], "-draft.txt");
    assert!(ch_dash_files[0]["diff"].as_str().unwrap().contains("+v3"));

    let ch_new = changes_with(&cwd, true, Some(&["-new.txt".into()])).unwrap();
    assert_eq!(ch_new["files"][0]["path"], "-new.txt");
    assert!(ch_new["files"][0]["diff"].as_str().unwrap().contains("+new dash"));

    let b = blob(&cwd, "-draft.txt", "HEAD").unwrap();
    assert_eq!(b["text"], "v2\n");

    let sh = show(&cwd, &hash, Some(&["-draft.txt".into(), "dir/[id].txt".into()])).unwrap();
    let sh_paths: Vec<&str> = sh["files"].as_array().unwrap().iter().map(|f| f["path"].as_str().unwrap()).collect();
    assert_eq!(sh_paths, vec!["-draft.txt", "dir/[id].txt"]);

    let bd = branch_diff(&cwd, Some("main"), true, Some(&["-draft.txt".into()])).unwrap();
    assert_eq!(bd["files"].as_array().unwrap().len(), 1);
    assert!(bd["files"][0]["diff"].as_str().unwrap().contains("+v3"));

    commit(&cwd, &["-new.txt".into()], "commit dash file").unwrap();
    assert_eq!(blob(&cwd, "-new.txt", "HEAD").unwrap()["text"], "new dash\n");

    discard(&cwd, &["-draft.txt".into()]).unwrap();
    assert_eq!(std::fs::read_to_string(repo.join("-draft.txt")).unwrap(), "v2\n");

    // Bracket-like filenames must remain literal without matching sibling files like `dir/i.txt`
    std::fs::write(repo.join("dir/[id].txt"), "glob-like v3\n").unwrap();
    std::fs::write(repo.join("dir/i.txt"), "sibling modified\n").unwrap();

    let ch_br = changes_with(&cwd, true, Some(&["dir/[id].txt".into()])).unwrap();
    let ch_br_files = ch_br["files"].as_array().unwrap();
    assert_eq!(ch_br_files.len(), 1);
    assert_eq!(ch_br_files[0]["path"], "dir/[id].txt");
    assert!(ch_br_files[0]["diff"].as_str().unwrap().contains("+glob-like v3"));

    commit(&cwd, &["dir/[id].txt".into()], "commit literal bracket").unwrap();
    assert_eq!(blob(&cwd, "dir/[id].txt", "HEAD").unwrap()["text"], "glob-like v3\n");
    assert_eq!(std::fs::read_to_string(repo.join("dir/i.txt")).unwrap(), "sibling modified\n");
    assert_eq!(git_ok(&repo, &["status", "--porcelain"]).unwrap().trim(), "M dir/i.txt");

    std::fs::write(repo.join("dir/[id].txt"), "glob-like v4\n").unwrap();
    discard(&cwd, &["dir/[id].txt".into()]).unwrap();
    assert_eq!(std::fs::read_to_string(repo.join("dir/[id].txt")).unwrap(), "glob-like v3\n");
    assert_eq!(std::fs::read_to_string(repo.join("dir/i.txt")).unwrap(), "sibling modified\n");
}

#[test]
fn hooks_do_not_inherit_git_literal_pathspecs() {
    let d = tempfile::tempdir().unwrap();
    let repo = d.path().join("repo");
    let hooks_dir = d.path().join("hooks");
    let wt_root = d.path().join("wt");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&hooks_dir).unwrap();

    let write_hook = |name: &str, body: &str| {
        let p = hooks_dir.join(name);
        std::fs::write(&p, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&p).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&p, perms).unwrap();
        }
    };

    write_hook(
        "pre-commit",
        "#!/bin/sh\nif [ -n \"${GIT_LITERAL_PATHSPECS:-}\" ] || [ -n \"${GIT_ICASE_PATHSPECS:-}\" ]; then\n  echo \"pathspec env leaked: literal=${GIT_LITERAL_PATHSPECS:-} icase=${GIT_ICASE_PATHSPECS:-}\" >&2\n  exit 1\nfi\ngit_dir=\"$(git rev-parse --git-dir)\" || exit 1\nmatched=\"$(git diff --cached --name-only -- '*.ts')\" || exit 1\nprintf '%s\\n' \"$matched\" > \"$git_dir/pre-commit-matched.txt\"\ntest -n \"$matched\"\n",
    );
    write_hook(
        "post-checkout",
        "#!/bin/sh\nif [ -n \"${GIT_LITERAL_PATHSPECS:-}\" ] || [ -n \"${GIT_ICASE_PATHSPECS:-}\" ]; then\n  echo \"pathspec env leaked: literal=${GIT_LITERAL_PATHSPECS:-} icase=${GIT_ICASE_PATHSPECS:-}\" >&2\n  exit 1\nfi\ngit_dir=\"$(git rev-parse --git-dir)\" || exit 1\nprintf '%s:%s' \"${GIT_LITERAL_PATHSPECS:-}\" \"${GIT_ICASE_PATHSPECS:-}\" > \"$git_dir/post-checkout-env.txt\"\ngit ls-files -- '*.ts' > \"$git_dir/post-checkout-matched.txt\"\n",
    );

    let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    run(&["config", "core.autocrlf", "false"]);
    std::fs::write(repo.join("README.md"), "init\n").unwrap();
    run(&["add", "README.md"]);
    run(&["commit", "-qm", "init"]);

    let hooks_fwd = hooks_dir.to_string_lossy().replace('\\', "/");
    run(&["config", "core.hooksPath", &hooks_fwd]);

    std::fs::write(repo.join("[id].ts"), "export const id = 1;\n").unwrap();
    std::fs::write(repo.join("i.ts"), "export const i = 2;\n").unwrap();
    let cwd = repo.to_string_lossy().to_string();

    commit(&cwd, &["[id].ts".into()], "commit with pre-commit hook").unwrap();
    let pre_matched = std::fs::read_to_string(repo.join(".git/pre-commit-matched.txt")).unwrap();
    assert_eq!(pre_matched.lines().collect::<Vec<_>>(), vec!["[id].ts"]);
    assert_eq!(git_ok(&repo, &["status", "--porcelain"]).unwrap().trim(), "?? i.ts");

    checkout(&cwd, "feat", true, None).unwrap();
    assert_eq!(std::fs::read_to_string(repo.join(".git/post-checkout-env.txt")).unwrap(), ":");
    let co_matched = std::fs::read_to_string(repo.join(".git/post-checkout-matched.txt")).unwrap();
    assert!(co_matched.lines().any(|l| l == "[id].ts"), "co_matched={co_matched:?}");

    let wt = worktree_add(&wt_root, &cwd, "wt1", None, None).unwrap();
    let wt_path = wt["path"].as_str().unwrap();
    let wt_git_raw = git_ok(Path::new(wt_path), &["rev-parse", "--git-dir"]).unwrap();
    let wt_git_p = Path::new(wt_git_raw.trim());
    let wt_git_dir = if wt_git_p.is_absolute() {
        wt_git_p.to_path_buf()
    } else {
        Path::new(wt_path).join(wt_git_p)
    };
    assert_eq!(std::fs::read_to_string(wt_git_dir.join("post-checkout-env.txt")).unwrap(), ":");
    let wt_matched = std::fs::read_to_string(wt_git_dir.join("post-checkout-matched.txt")).unwrap();
    assert!(wt_matched.lines().any(|l| l == "[id].ts"), "wt_matched={wt_matched:?}");
}

#[test]
fn git_cmd_clears_pathspec_env_vars_and_isolates_case_differing_files() {
    let d = tempfile::tempdir().unwrap();
    let repo = d.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();

    let cmd = git_cmd(&repo, &["commit", "-m", "x", "--", ":(literal)Foo.ts"]);
    let envs: std::collections::HashMap<_, _> = cmd.get_envs().collect();
    for key in [
        "GIT_LITERAL_PATHSPECS",
        "GIT_ICASE_PATHSPECS",
        "GIT_GLOB_PATHSPECS",
        "GIT_NOGLOB_PATHSPECS",
    ] {
        assert_eq!(
            envs.get(std::ffi::OsStr::new(key)),
            Some(&None),
            "{key} should be cleared on git child processes"
        );
    }

    // Case-insensitive filesystems cannot hold both `Foo.ts` and `foo.ts` simultaneously.
    std::fs::write(repo.join("Foo.ts"), "upper v1\n").unwrap();
    if repo.join("foo.ts").exists() {
        return;
    }

    let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    run(&["config", "core.autocrlf", "false"]);
    std::fs::write(repo.join("foo.ts"), "lower v1\n").unwrap();
    run(&["add", "--", ":(literal)Foo.ts", ":(literal)foo.ts"]);
    run(&["commit", "-qm", "init"]);

    std::fs::write(repo.join("Foo.ts"), "upper v2\n").unwrap();
    std::fs::write(repo.join("foo.ts"), "lower v2\n").unwrap();

    let cwd = repo.to_string_lossy().to_string();
    commit(&cwd, &["Foo.ts".into()], "commit upper only").unwrap();
    assert_eq!(blob(&cwd, "Foo.ts", "HEAD").unwrap()["text"], "upper v2\n");
    assert_eq!(blob(&cwd, "foo.ts", "HEAD").unwrap()["text"], "lower v1\n");
    assert_eq!(git_ok(&repo, &["status", "--porcelain"]).unwrap().trim(), "M foo.ts");

    std::fs::write(repo.join("Foo.ts"), "upper v3\n").unwrap();
    discard(&cwd, &["Foo.ts".into()]).unwrap();
    assert_eq!(std::fs::read_to_string(repo.join("Foo.ts")).unwrap(), "upper v2\n");
    assert_eq!(std::fs::read_to_string(repo.join("foo.ts")).unwrap(), "lower v2\n");
}

#[test]
fn commit_detects_same_size_racy_git_edits_across_temp_index() {
    let d = tempfile::tempdir().unwrap();
    let repo = d.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    run(&["config", "core.autocrlf", "false"]);
    run(&["config", "core.trustctime", "false"]);

    let past_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        .saturating_sub(5);
    let past = std::time::UNIX_EPOCH + std::time::Duration::from_secs(past_secs);
    let set_mtime = |p: &Path, t: std::time::SystemTime| {
        std::fs::File::options().write(true).open(p).unwrap().set_modified(t).unwrap();
    };

    let a = repo.join("a.txt");
    let b = repo.join("b.txt");
    std::fs::write(&a, "alpha v1\n").unwrap();
    std::fs::write(&b, "bravo v1\n").unwrap();
    set_mtime(&a, past);
    run(&["add", "."]);
    run(&["commit", "-qm", "init"]);

    // Pin `.git/index` mtime to `past` alongside `a.txt` (`ce.mtime == index.mtime`),
    // then write same-length v2 contents backdated to `past`.
    set_mtime(&repo.join(".git/index"), past);
    std::fs::write(&a, "alpha v2\n").unwrap();
    set_mtime(&a, past);
    std::fs::write(&b, "bravo v2\n").unwrap();

    let cwd = repo.to_string_lossy().to_string();
    commit(&cwd, &["a.txt".into()], "commit racy a").unwrap();
    assert_eq!(blob(&cwd, "a.txt", "HEAD").unwrap()["text"], "alpha v2\n");
    assert_eq!(blob(&cwd, "b.txt", "HEAD").unwrap()["text"], "bravo v1\n");
    assert_eq!(git_ok(&repo, &["status", "--porcelain"]).unwrap().trim(), "M b.txt");
}

#[test]
fn commit_handles_large_batches_and_validates_fallback_cmdline_limit() {
    assert_eq!(parse_git_version("git version 2.25.1"), Some((2, 25)));
    assert_eq!(parse_git_version("git version 2.26.0"), Some((2, 26)));
    assert_eq!(parse_git_version("git version 2.39.5"), Some((2, 39)));
    assert_eq!(parse_git_version("git version 2.54.0.windows.1"), Some((2, 54)));
    assert_eq!(parse_git_version("git version 2.39.3 (Apple Git-146)"), Some((2, 39)));
    assert_eq!(parse_git_version("not-a-version"), None);

    let d = tempfile::tempdir().unwrap();
    let repo = d.path().join("repo");
    std::fs::create_dir_all(repo.join("batch")).unwrap();
    let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    run(&["config", "core.autocrlf", "false"]);
    std::fs::write(repo.join("staged-del.txt"), "del\n").unwrap();
    std::fs::write(repo.join("untouched.txt"), "keep v1\n").unwrap();
    std::fs::write(repo.join("small.txt"), "small v1\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "init"]);

    std::fs::write(repo.join("untouched.txt"), "keep v2\n").unwrap();
    std::fs::write(repo.join("small.txt"), "small v2\n").unwrap();
    run(&["rm", "-q", "staged-del.txt"]);

    let pad = "a".repeat(80);
    let mut batch_paths: Vec<String> = Vec::with_capacity(360);
    for i in 0..360 {
        let rel = format!("batch/file_{i:04}_{pad}.txt");
        std::fs::write(repo.join(&rel), format!("{i}\n")).unwrap();
        batch_paths.push(rel);
    }

    let lit_batch: Vec<String> = batch_paths.iter().map(|p| literal_pathspec(p)).collect();
    let mut oversized_args = vec!["commit", "-m", "too long", "--"];
    oversized_args.extend(lit_batch.iter().map(String::as_str));
    assert!(estimate_cmdline_utf16(&oversized_args) > WINDOWS_CMDLINE_MAX);

    let cwd = repo.to_string_lossy().to_string();
    let too_long = commit_with_options(&cwd, &batch_paths, "too long", Some(false), Some(WINDOWS_CMDLINE_MAX));
    assert!(too_long.is_err());
    assert_eq!(git_ok(&repo, &["diff", "--cached", "--name-only"]).unwrap().trim(), "staged-del.txt");

    // Asymmetric case: `git add` fits when staged deletions are omitted, while `git commit` exceeds the limit.
    let lit_small = literal_pathspec("small.txt");
    let lit_del = literal_pathspec("staged-del.txt");
    let add_est = estimate_cmdline_utf16(&["add", "-A", "--", &lit_small]);
    let commit_est = estimate_cmdline_utf16(&["commit", "-m", "asymmetric", "--", &lit_small, &lit_del]);
    assert!(add_est < commit_est);
    let asym_err = commit_with_options(
        &cwd,
        &["small.txt".into(), "staged-del.txt".into()],
        "asymmetric",
        Some(false),
        Some(add_est),
    );
    assert!(asym_err.is_err());
    assert_eq!(git_ok(&repo, &["diff", "--cached", "--name-only"]).unwrap().trim(), "staged-del.txt");

    // Primary path on Git >= 2.26 streams all paths (and staged deletions) through stdin.
    let mut all_paths = batch_paths.clone();
    all_paths.push("staged-del.txt".into());
    commit(&cwd, &all_paths, "batch commit via stdin").unwrap();

    let head_tree = git_ok(&repo, &["ls-tree", "-r", "--name-only", "HEAD"]).unwrap();
    let committed: std::collections::HashSet<&str> = head_tree.lines().collect();
    assert_eq!(committed.len(), 362);
    assert!(!committed.contains("staged-del.txt"));
    for p in &batch_paths {
        assert!(committed.contains(p.as_str()), "missing committed path {p}");
    }
    let st_lines: Vec<String> = git_ok(&repo, &["status", "--porcelain"])
        .unwrap()
        .lines()
        .map(|l| l.trim().to_string())
        .collect();
    assert_eq!(st_lines, vec!["M small.txt", "M untouched.txt"]);
}

#[test]
fn changes_reports_upstream_ahead_behind() {
    assert_eq!(parse_status_branch_track("## No commits yet on main"), (None, None));
    assert_eq!(parse_status_branch_track("## HEAD (no branch)"), (None, None));
    assert_eq!(parse_status_branch_track("## main"), (None, None));
    assert_eq!(parse_status_branch_track("## main...origin/main"), (Some(0), Some(0)));
    assert_eq!(parse_status_branch_track("## main...origin/main [ahead 2]"), (Some(2), Some(0)));
    assert_eq!(parse_status_branch_track("## main...origin/main [behind 3]"), (Some(0), Some(3)));
    assert_eq!(parse_status_branch_track("## main...origin/main [ahead 2, behind 3]"), (Some(2), Some(3)));
    assert_eq!(parse_status_branch_track("## main...origin/main [gone]"), (None, None));
    assert_eq!(parse_status_branch_track("## main...origin/main [ahead 1, gone]"), (None, None));

    let tmp = tempfile::tempdir().unwrap();
    let remote = tmp.path().join("remote.git");
    let repo = tmp.path().join("repo");
    let other = tmp.path().join("other");

    let run_in = |dir: &Path, args: &[&str]| {
        let out = std::process::Command::new("git").args(args).current_dir(dir).output().unwrap();
        assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
    };

    std::fs::create_dir_all(&remote).unwrap();
    run_in(&remote, &["init", "--bare", "-q", "-b", "main"]);
    std::fs::create_dir_all(&repo).unwrap();
    run_in(&repo, &["init", "-q", "-b", "main"]);
    run_in(&repo, &["config", "user.email", "t@t"]);
    run_in(&repo, &["config", "user.name", "t"]);
    std::fs::write(repo.join("a.txt"), "v1\n").unwrap();
    run_in(&repo, &["add", "a.txt"]);
    run_in(&repo, &["commit", "-qm", "init"]);

    let cwd = repo.to_string_lossy().to_string();
    let no_upstream = changes_with(&cwd, false, None).unwrap();
    assert!(no_upstream["ahead"].is_null());
    assert!(no_upstream["behind"].is_null());

    run_in(&repo, &["remote", "add", "origin", remote.to_str().unwrap()]);
    run_in(&repo, &["push", "-q", "-u", "origin", "main"]);

    let synced = changes_with(&cwd, false, None).unwrap();
    assert_eq!(synced["ahead"], 0);
    assert_eq!(synced["behind"], 0);

    // Second clone pushes a remote commit while local also creates a divergent commit.
    let clone_out = std::process::Command::new("git")
        .args(["clone", "-q", remote.to_str().unwrap(), other.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(clone_out.status.success());
    run_in(&other, &["config", "user.email", "t@t"]);
    run_in(&other, &["config", "user.name", "t"]);
    std::fs::write(other.join("b.txt"), "remote\n").unwrap();
    run_in(&other, &["add", "b.txt"]);
    run_in(&other, &["commit", "-qm", "remote commit"]);
    run_in(&other, &["push", "-q", "origin", "main"]);

    std::fs::write(repo.join("a.txt"), "local\n").unwrap();
    run_in(&repo, &["add", "a.txt"]);
    run_in(&repo, &["commit", "-qm", "local commit"]);
    run_in(&repo, &["fetch", "-q", "origin"]);

    let diverged = changes_with(&cwd, false, None).unwrap();
    assert_eq!(diverged["ahead"], 1);
    assert_eq!(diverged["behind"], 1);

    run_in(&repo, &["reset", "--hard", "-q", "origin/main~1"]);
    let behind_only = changes_with(&cwd, false, None).unwrap();
    assert_eq!(behind_only["ahead"], 0);
    assert_eq!(behind_only["behind"], 1);
}

#[test]
fn changes_with_single_path_preserves_rename_from_either_side() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    let run = |args: &[&str]| {
        let out = std::process::Command::new("git").args(args).current_dir(repo).output().unwrap();
        assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
    };
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    std::fs::write(repo.join("old.txt"), "hello\nworld\n").unwrap();
    run(&["add", "old.txt"]);
    run(&["commit", "-qm", "init"]);
    run(&["mv", "old.txt", "new.txt"]);

    let cwd = repo.to_string_lossy().to_string();
    for side in ["new.txt", "old.txt"] {
        let ch = changes_with(&cwd, true, Some(&[side.into()])).unwrap();
        let files = ch["files"].as_array().unwrap();
        assert_eq!(files.len(), 1, "side={side}: {files:?}");
        assert_eq!(files[0]["path"], "new.txt");
        assert_eq!(files[0]["oldPath"], "old.txt");
        assert!(files[0]["status"].as_str().unwrap().contains('R'));
        assert!(files[0]["diff"].as_str().unwrap().contains("rename from old.txt"));
    }

    // Also when renamed and modified in working tree
    std::fs::write(repo.join("new.txt"), "hello\nworld\nmore\n").unwrap();
    for side in ["new.txt", "old.txt"] {
        let ch = changes_with(&cwd, true, Some(&[side.into()])).unwrap();
        let files = ch["files"].as_array().unwrap();
        assert_eq!(files.len(), 1, "modified side={side}: {files:?}");
        assert_eq!(files[0]["path"], "new.txt");
        assert_eq!(files[0]["oldPath"], "old.txt");
        assert!(files[0]["diff"].as_str().unwrap().contains("+more"));
    }
}

#[cfg(unix)]
#[test]
fn discard_and_blob_preserve_literal_backslash_on_unix() {
    let d = tempfile::tempdir().unwrap();
    let repo = d.path().join("repo");
    std::fs::create_dir_all(repo.join("a")).unwrap();
    let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    std::fs::write(repo.join("a/b.txt"), "slash v1\n").unwrap();
    std::fs::write(repo.join(r"a\b.txt"), "backslash v1\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "init"]);

    std::fs::write(repo.join("a/b.txt"), "slash dirty\n").unwrap();
    std::fs::write(repo.join(r"a\b.txt"), "backslash dirty\n").unwrap();
    let cwd = repo.to_string_lossy().to_string();

    assert_eq!(blob(&cwd, r"a\b.txt", "HEAD").unwrap()["text"], "backslash v1\n");
    discard(&cwd, &[r"a\b.txt".into()]).unwrap();
    assert_eq!(std::fs::read_to_string(repo.join(r"a\b.txt")).unwrap(), "backslash v1\n");
    assert_eq!(std::fs::read_to_string(repo.join("a/b.txt")).unwrap(), "slash dirty\n");
}

#[test]
fn commit_preserves_real_index_on_hook_failure_and_works_on_unborn_and_worktree() {
    let d = tempfile::tempdir().unwrap();
    let repo = d.path().join("repo");
    let hooks_dir = d.path().join("hooks");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&hooks_dir).unwrap();
    let hook_path = hooks_dir.join("pre-commit");
    std::fs::write(&hook_path, "#!/bin/sh\nexit 1\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&hook_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&hook_path, perms).unwrap();
    }

    let run = |dir: &Path, a: &[&str]| assert!(git(dir, a).unwrap().status.success(), "{a:?}");
    // 1. Unborn repo: initial commit of one file leaves second untracked file untouched
    run(&repo, &["init", "-q", "-b", "main"]);
    run(&repo, &["config", "user.email", "t@t"]);
    run(&repo, &["config", "user.name", "t"]);
    run(&repo, &["config", "core.autocrlf", "false"]);
    std::fs::write(repo.join("first.txt"), "one\n").unwrap();
    std::fs::write(repo.join("untracked.txt"), "later\n").unwrap();
    let cwd = repo.to_string_lossy().to_string();
    commit(&cwd, &["first.txt".into()], "initial commit").unwrap();
    assert_eq!(git_ok(&repo, &["status", "--porcelain"]).unwrap().trim(), "?? untracked.txt");

    // 2. Partial hunk staged + failing pre-commit hook: real index stays untouched
    std::fs::write(repo.join("partial.txt"), "hunk1\na\nb\nc\nd\ne\nf\n").unwrap();
    run(&repo, &["add", "partial.txt"]);
    run(&repo, &["commit", "-qm", "add partial"]);
    // Stage only line 1 change using `git add -p` style index update: modify line 1, stage, then modify line 7
    std::fs::write(repo.join("partial.txt"), "hunk1-staged\na\nb\nc\nd\ne\nf\n").unwrap();
    run(&repo, &["add", "partial.txt"]);
    std::fs::write(repo.join("partial.txt"), "hunk1-staged\na\nb\nc\nd\ne\nf-unstaged\n").unwrap();
    let cached_before = git_ok(&repo, &["diff", "--cached", "partial.txt"]).unwrap();
    assert!(cached_before.contains("+hunk1-staged") && !cached_before.contains("+f-unstaged"));

    let hooks_fwd = hooks_dir.to_string_lossy().replace('\\', "/");
    run(&repo, &["config", "core.hooksPath", &hooks_fwd]);
    let err = commit(&cwd, &["partial.txt".into(), "untracked.txt".into()], "should fail").unwrap_err();
    let _ = err;
    let cached_after = git_ok(&repo, &["diff", "--cached", "partial.txt"]).unwrap();
    assert_eq!(cached_after, cached_before);
    let status_after = git_ok(&repo, &["status", "--porcelain"]).unwrap();
    assert!(status_after.contains("MM partial.txt"), "{status_after}");
    assert!(status_after.contains("?? untracked.txt"), "{status_after}");

    // 3. Linked worktree commit succeeds cleanly without touching unrelated staged changes
    run(&repo, &["config", "--unset", "core.hooksPath"]);
    let wt = d.path().join("wt-feature");
    run(&repo, &["worktree", "add", "-q", "-b", "feature", wt.to_str().unwrap()]);
    std::fs::write(wt.join("wt_keep.txt"), "keep staged\n").unwrap();
    run(&wt, &["add", "wt_keep.txt"]);
    std::fs::write(wt.join("wt_commit.txt"), "commit me\n").unwrap();
    let wt_cwd = wt.to_string_lossy().to_string();
    commit(&wt_cwd, &["wt_commit.txt".into()], "commit in worktree").unwrap();
    assert_eq!(git_ok(&wt, &["status", "--porcelain"]).unwrap().trim(), "A  wt_keep.txt");
    assert_eq!(blob(&wt_cwd, "wt_commit.txt", "HEAD").unwrap()["text"], "commit me\n");
}

#[test]
fn commit_preserves_concurrently_staged_changes_during_hook() {
    let d = tempfile::tempdir().unwrap();
    let repo = d.path().join("repo");
    let hooks_dir = d.path().join("hooks");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&hooks_dir).unwrap();
    let run = |dir: &Path, a: &[&str]| assert!(git(dir, a).unwrap().status.success(), "{a:?}");
    run(&repo, &["init", "-q", "-b", "main"]);
    run(&repo, &["config", "user.email", "t@t"]);
    run(&repo, &["config", "user.name", "t"]);
    run(&repo, &["config", "core.autocrlf", "false"]);

    std::fs::write(repo.join("a.txt"), "v1\n").unwrap();
    std::fs::write(repo.join("b.txt"), "b1\n").unwrap();
    std::fs::write(repo.join("keep.txt"), "k1\n").unwrap();
    run(&repo, &["add", "."]);
    run(&repo, &["commit", "-qm", "init"]);

    std::fs::write(repo.join("keep.txt"), "k-staged\n").unwrap();
    run(&repo, &["add", "keep.txt"]);
    std::fs::write(repo.join("a.txt"), "v2\n").unwrap();
    std::fs::write(repo.join("b.txt"), "b2\n").unwrap();

    let repo_fwd = repo.to_string_lossy().replace('\\', "/");
    let a_fwd = repo.join("a.txt").to_string_lossy().replace('\\', "/");
    let hook_path = hooks_dir.join("pre-commit");
    std::fs::write(
        &hook_path,
        format!(
            "#!/bin/sh\nunset GIT_INDEX_FILE\nprintf 'v3-concurrent\\n' > \"{a_fwd}\"\ngit -C \"{repo_fwd}\" add a.txt\n"
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&hook_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&hook_path, perms).unwrap();
    }
    let hooks_fwd = hooks_dir.to_string_lossy().replace('\\', "/");
    run(&repo, &["config", "core.hooksPath", &hooks_fwd]);

    let cwd = repo.to_string_lossy().to_string();
    let res = commit(&cwd, &["a.txt".into(), "b.txt".into()], "commit v2").unwrap();
    assert!(res["commit"].as_str().is_some_and(|s| !s.is_empty()), "{res}");
    assert!(res.get("indexSyncWarning").is_none(), "{res}");

    // HEAD received v2 for a.txt and b2 for b.txt; real index preserved v3-concurrent for a.txt and k-staged for keep.txt
    assert_eq!(blob(&cwd, "a.txt", "HEAD").unwrap()["text"], "v2\n");
    assert_eq!(blob(&cwd, "b.txt", "HEAD").unwrap()["text"], "b2\n");
    assert_eq!(git_ok(&repo, &["show", ":a.txt"]).unwrap(), "v3-concurrent\n");
    assert_eq!(git_ok(&repo, &["show", ":b.txt"]).unwrap(), "b2\n");
    assert_eq!(git_ok(&repo, &["show", ":keep.txt"]).unwrap(), "k-staged\n");
}

#[test]
fn commit_returns_created_commit_when_real_index_is_locked() {
    let d = tempfile::tempdir().unwrap();
    let repo = d.path().join("repo");
    let hooks_dir = d.path().join("hooks");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&hooks_dir).unwrap();
    let run = |dir: &Path, a: &[&str]| assert!(git(dir, a).unwrap().status.success(), "{a:?}");
    run(&repo, &["init", "-q", "-b", "main"]);
    run(&repo, &["config", "user.email", "t@t"]);
    run(&repo, &["config", "user.name", "t"]);
    run(&repo, &["config", "core.autocrlf", "false"]);

    std::fs::write(repo.join("f.txt"), "v1\n").unwrap();
    run(&repo, &["add", "f.txt"]);
    run(&repo, &["commit", "-qm", "init"]);
    std::fs::write(repo.join("f.txt"), "v2\n").unwrap();

    let idx_rel = git_ok(&repo, &["rev-parse", "--git-path", "index"]).unwrap();
    let lock_path = repo.join(format!("{}.lock", idx_rel.trim()));
    let lock_fwd = lock_path.to_string_lossy().replace('\\', "/");
    let hook_path = hooks_dir.join("pre-commit");
    std::fs::write(&hook_path, format!("#!/bin/sh\n: > \"{lock_fwd}\"\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&hook_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&hook_path, perms).unwrap();
    }
    let hooks_fwd = hooks_dir.to_string_lossy().replace('\\', "/");
    run(&repo, &["config", "core.hooksPath", &hooks_fwd]);

    let cwd = repo.to_string_lossy().to_string();
    let res = commit(&cwd, &["f.txt".into()], "commit with lock").unwrap();
    let _ = std::fs::remove_file(&lock_path);
    let head = git_ok(&repo, &["rev-parse", "--short", "HEAD"]).unwrap();
    assert_eq!(res["commit"].as_str(), Some(head.trim()));
    assert!(res["indexSyncWarning"].as_str().is_some_and(|s| !s.is_empty()), "{res}");
    assert_eq!(blob(&cwd, "f.txt", "HEAD").unwrap()["text"], "v2\n");
}

#[test]
fn restore_checkpoint_restores_modified_and_deletes_new_files_without_touching_ignored() {
    let d = tempfile::tempdir().unwrap();
    let repo = d.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    run(&["config", "core.autocrlf", "false"]);
    std::fs::write(repo.join(".gitignore"), "ignored.log\n").unwrap();
    std::fs::write(repo.join("keep.txt"), "v1\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "init"]);
    std::fs::write(repo.join("ignored.log"), "secret\n").unwrap();

    let cwd = repo.to_string_lossy().to_string();
    let ref_base = "refs/yi/checkpoints/test-s/t1-base";
    capture_checkpoint(&cwd, ref_base).unwrap();

    std::fs::write(repo.join("keep.txt"), "v2-bad\n").unwrap();
    std::fs::write(repo.join("added.txt"), "extra\n").unwrap();

    let restored = restore_checkpoint(&cwd, ref_base, None).unwrap();
    assert!(restored >= 2, "expected >=2 restored paths, got {restored}");
    assert_eq!(std::fs::read_to_string(repo.join("keep.txt")).unwrap(), "v1\n");
    assert!(!repo.join("added.txt").exists());
    assert_eq!(std::fs::read_to_string(repo.join("ignored.log")).unwrap(), "secret\n");
}

#[test]
fn merge_keep_conflicts_reports_status_and_aborts_cleanly() {
    let d = tempfile::tempdir().unwrap();
    let repo = d.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    run(&["config", "core.autocrlf", "false"]);
    std::fs::write(repo.join("shared.txt"), "base\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "init"]);

    run(&["checkout", "-qb", "feat"]);
    std::fs::write(repo.join("shared.txt"), "feat-version\n").unwrap();
    run(&["commit", "-qam", "feat change"]);

    run(&["checkout", "-q", "main"]);
    std::fs::write(repo.join("shared.txt"), "main-version\n").unwrap();
    run(&["commit", "-qam", "main change"]);

    let cwd = repo.to_string_lossy().to_string();
    let res = merge_with(&cwd, "feat", None, false, None, true).unwrap();
    assert_eq!(res["conflicts"], true);
    assert_eq!(res["operation"], "merge");

    let st = conflict_status(&cwd).unwrap();
    assert_eq!(st["inConflict"], true);
    assert_eq!(st["operation"], "merge");
    assert_eq!(st["files"][0], "shared.txt");

    let ab = conflict_abort(&cwd).unwrap();
    assert_eq!(ab["aborted"], "merge");
    let st2 = conflict_status(&cwd).unwrap();
    assert_eq!(st2["inConflict"], false);
    assert_eq!(std::fs::read_to_string(repo.join("shared.txt")).unwrap(), "main-version\n");
}

#[test]
fn generate_commit_msg_summarizes_changes() {
    let d = tempfile::tempdir().unwrap();
    let repo = d.path().join("repo");
    std::fs::create_dir_all(repo.join("docs")).unwrap();
    let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    std::fs::write(repo.join("README.md"), "hi\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "init"]);

    std::fs::write(repo.join("docs/guide.md"), "updated\n").unwrap();
    let cwd = repo.to_string_lossy().to_string();
    let res = generate_commit_msg(&cwd, None).unwrap();
    let msg = res["message"].as_str().unwrap();
    assert!(msg.starts_with("docs(docs):"), "unexpected msg: {msg}");
}

#[test]
fn merge_preview_and_worktreeless_merge_do_not_disturb_dirty_main_checkout() {
    let d = tempfile::tempdir().unwrap();
    let repo = d.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    run(&["config", "core.autocrlf", "false"]);
    run(&["config", "commit.gpgsign", "false"]);
    std::fs::write(repo.join("base.txt"), "v1\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "init"]);

    // Create target branch `release` (unchecked out later), an FF branch `feat-ff`, and a divergent `feat` branch
    run(&["checkout", "-qb", "release"]);
    std::fs::write(repo.join("rel.txt"), "rel1\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "release commit"]);

    run(&["checkout", "-qb", "feat-ff", "release"]);
    std::fs::write(repo.join("ff.txt"), "ff1\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "feat: fast-forward"]);

    run(&["checkout", "-qb", "feat", "main"]);
    std::fs::write(repo.join("feat.txt"), "feat1\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "feat: add feat.txt"]);

    // Dirty the main checkout on `main`
    run(&["checkout", "-q", "main"]);
    std::fs::write(repo.join("dirty.txt"), "uncommitted\n").unwrap();

    let cwd = repo.to_string_lossy().to_string();

    // Fast-forward worktree-less merge works on ALL Git versions even when `main` is dirty
    let pv_ff = merge_preview(&cwd, "feat-ff", Some("release"), "merge").unwrap();
    assert_eq!(pv_ff["canFastForward"], true);
    assert_eq!(pv_ff["commitsAhead"], 1);
    assert_eq!(pv_ff["hasConflicts"], false);
    let m_ff = merge_with(&cwd, "feat-ff", Some("release"), false, None, false).unwrap();
    assert_eq!(m_ff["fastForward"], true);
    assert_eq!(m_ff["worktreeless"], true);
    assert_eq!(git_ok(&repo, &["symbolic-ref", "--short", "HEAD"]).unwrap().trim(), "main");
    assert_eq!(git_ok(&repo, &["show", "release:ff.txt"]).unwrap(), "ff1\n");

    // Divergent preview & worktree-less 3-way merge (requires Git >= 2.38)
    let pv = merge_preview(&cwd, "feat", Some("release"), "merge").unwrap();
    assert_eq!(pv["sameBranch"], false);
    assert_eq!(pv["alreadyUpToDate"], false);
    assert_eq!(pv["commitsAhead"], 1);
    assert_eq!(pv["commitsBehind"], 2);
    assert_eq!(pv["canFastForward"], false);
    assert_eq!(pv["commitSubjects"][0], "feat: add feat.txt");
    assert_eq!(pv["hasConflicts"], false);
    assert_eq!(pv["targetDirtyCount"], 0);

    if supports_merge_tree_write_tree(&repo) {
        let m = merge_with(&cwd, "feat", Some("release"), false, None, false).unwrap();
        assert_eq!(m["alreadyUpToDate"], false);
        assert_eq!(m["worktreeless"], true);
        assert_eq!(git_ok(&repo, &["symbolic-ref", "--short", "HEAD"]).unwrap().trim(), "main");
        assert_eq!(std::fs::read_to_string(repo.join("dirty.txt")).unwrap(), "uncommitted\n");
        assert_eq!(git_ok(&repo, &["show", "release:feat.txt"]).unwrap(), "feat1\n");
        assert_eq!(git_ok(&repo, &["show", "release:rel.txt"]).unwrap(), "rel1\n");

        // Second merge is already up to date
        let m2 = merge_with(&cwd, "feat", Some("release"), false, None, false).unwrap();
        assert_eq!(m2["alreadyUpToDate"], true);
    }
}

#[test]
fn worktreeless_squash_and_conflict_preview_behave_safely() {
    let d = tempfile::tempdir().unwrap();
    let repo = d.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    run(&["config", "core.autocrlf", "false"]);
    run(&["config", "commit.gpgsign", "false"]);
    std::fs::write(repo.join("shared.txt"), "base\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "init"]);

    run(&["checkout", "-qb", "release"]);
    std::fs::write(repo.join("shared.txt"), "release-line\n").unwrap();
    run(&["commit", "-qam", "release edit"]);

    run(&["checkout", "-qb", "feat-conflict", "main"]);
    std::fs::write(repo.join("shared.txt"), "feat-line\n").unwrap();
    run(&["commit", "-qam", "feat conflict edit"]);

    run(&["checkout", "-qb", "feat-clean", "release"]);
    std::fs::write(repo.join("clean.txt"), "ok\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "feat: clean addition"]);

    run(&["checkout", "-q", "main"]);
    let cwd = repo.to_string_lossy().to_string();

    // Conflict preview & safe abort without moving release
    let rel_before = git_ok(&repo, &["rev-parse", "refs/heads/release"]).unwrap();
    let pv = merge_preview(&cwd, "feat-conflict", Some("release"), "merge").unwrap();
    if supports_merge_tree_write_tree(&repo) {
        assert_eq!(pv["conflictCheckSupported"], true);
        assert_eq!(pv["hasConflicts"], true);
        assert_eq!(pv["conflictFiles"][0], "shared.txt");
    }
    let err = merge_with(&cwd, "feat-conflict", Some("release"), false, None, false).unwrap_err();
    let app = err.downcast_ref::<AppError>().unwrap();
    assert_eq!(app.detail.as_ref().map(|d| d.key.as_str()), Some("git.mergeConflictAborted"));
    assert_eq!(git_ok(&repo, &["rev-parse", "refs/heads/release"]).unwrap(), rel_before);

    // Worktree-less squash into release creates 1-parent commit with custom message
    let sq = merge_with(&cwd, "feat-clean", Some("release"), true, Some("feat: squashed clean"), false).unwrap();
    assert_eq!(sq["alreadyUpToDate"], false);
    assert_eq!(
        git_ok(&repo, &["log", "-1", "--format=%s", "refs/heads/release"]).unwrap().trim(),
        "feat: squashed clean"
    );
    // Repeating the identical squash produces same tree -> alreadyUpToDate (no empty commit)
    let rel_after = git_ok(&repo, &["rev-parse", "refs/heads/release"]).unwrap();
    if supports_merge_tree_write_tree(&repo) {
        let pv_after = merge_preview(&cwd, "feat-clean", Some("release"), "merge").unwrap();
        assert_eq!(pv_after["alreadyUpToDate"], true);
        assert_eq!(pv_after["commitsAhead"], 0);
    }
    let sq2 = merge_with(&cwd, "feat-clean", Some("release"), true, Some("feat: empty"), false).unwrap();
    assert_eq!(sq2["alreadyUpToDate"], true);
    assert_eq!(git_ok(&repo, &["rev-parse", "refs/heads/release"]).unwrap(), rel_after);
}

#[test]
fn push_explicit_branch_uses_branch_specific_upstream_remote_and_ref() {
    let d = tempfile::tempdir().unwrap();
    let remote_bare = d.path().join("upstream.git");
    let repo = d.path().join("repo");
    std::fs::create_dir_all(&remote_bare).unwrap();
    std::fs::create_dir_all(&repo).unwrap();
    assert!(git(&remote_bare, &["init", "--bare", "-q"]).unwrap().status.success());

    let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    run(&["config", "commit.gpgsign", "false"]);
    std::fs::write(repo.join("a.txt"), "v1\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "init"]);

    let bare_str = remote_bare.to_string_lossy().to_string();
    run(&["remote", "add", "upstream", &bare_str]);
    run(&["checkout", "-qb", "local-rel"]);
    std::fs::write(repo.join("rel.txt"), "v1\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "rel init"]);
    run(&["push", "-u", "upstream", "refs/heads/local-rel:refs/heads/release-v2"]);

    // Add another commit on local-rel, then switch back to main
    std::fs::write(repo.join("rel.txt"), "v2\n").unwrap();
    run(&["commit", "-qam", "rel v2"]);
    let expected_oid = git_ok(&repo, &["rev-parse", "refs/heads/local-rel"]).unwrap();
    run(&["checkout", "-q", "main"]);

    let cwd = repo.to_string_lossy().to_string();
    let res = push_with(&cwd, None, Some("local-rel"), false, false).unwrap();
    assert_eq!(res["remote"], "upstream");
    assert_eq!(res["branch"], "local-rel");
    let pushed_oid = git_ok(&remote_bare, &["rev-parse", "refs/heads/release-v2"]).unwrap();
    assert_eq!(pushed_oid, expected_oid);
}

#[test]
fn push_with_rejects_arbitrary_urls_ext_and_unconfigured_remotes() {
    let d = tempfile::tempdir().unwrap();
    let remote_bare = d.path().join("origin.git");
    let repo = d.path().join("repo");
    std::fs::create_dir_all(&remote_bare).unwrap();
    std::fs::create_dir_all(&repo).unwrap();
    assert!(git(&remote_bare, &["init", "--bare", "-q"]).unwrap().status.success());

    let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    run(&["config", "commit.gpgsign", "false"]);
    std::fs::write(repo.join("a.txt"), "v1\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "init"]);
    let bare_str = remote_bare.to_string_lossy().to_string();
    run(&["remote", "add", "origin", &bare_str]);

    let cwd = repo.to_string_lossy().to_string();
    for bad in [
        "https://evil.example/exfil.git",
        "file:///tmp/evil.git",
        "ext::sh -c id",
        "/tmp/local-path.git",
        "--upload-pack=sh",
        "unconfigured-remote",
    ] {
        let err = push_with(&cwd, Some(bad), None, false, false).unwrap_err();
        let app = err.downcast_ref::<AppError>().expect("AppError expected");
        assert_eq!(app.code, error_codes::INVALID_PARAMS, "push remote={bad}");
        assert_eq!(
            app.detail.as_ref().map(|d| d.key.as_str()),
            Some("git.invalidRemoteName"),
            "push remote={bad}"
        );

        let fetch_err = fetch(&cwd, Some(bad), false).unwrap_err();
        let fetch_app = fetch_err.downcast_ref::<AppError>().expect("AppError expected");
        assert_eq!(fetch_app.code, error_codes::INVALID_PARAMS, "fetch remote={bad}");
        assert_eq!(
            fetch_app.detail.as_ref().map(|d| d.key.as_str()),
            Some("git.invalidRemoteName"),
            "fetch remote={bad}"
        );
    }

    // Valid configured remote still succeeds for both push and fetch
    let ok = push_with(&cwd, Some("origin"), None, false, false).unwrap();
    assert_eq!(ok["remote"], "origin");
    fetch(&cwd, Some("origin"), false).unwrap();
}

#[test]
fn local_tracking_remote_dot_is_ignored_as_remote_upstream() {
    let d = tempfile::tempdir().unwrap();
    let remote_bare = d.path().join("origin.git");
    let repo = d.path().join("repo");
    std::fs::create_dir_all(&remote_bare).unwrap();
    std::fs::create_dir_all(&repo).unwrap();
    assert!(git(&remote_bare, &["init", "--bare", "-q"]).unwrap().status.success());

    let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    run(&["config", "commit.gpgsign", "false"]);
    std::fs::write(repo.join("a.txt"), "v1\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "init"]);

    // Track local branch `main` (`branch.rel-local.remote = "."`) with no real remote yet
    run(&["checkout", "-qb", "rel-local", "--track", "main"]);
    std::fs::write(repo.join("rel.txt"), "r1\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "rel commit"]);
    run(&["checkout", "-qb", "feat", "rel-local"]);
    std::fs::write(repo.join("f.txt"), "f1\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "feat commit"]);

    let cwd = repo.to_string_lossy().to_string();
    let pv = merge_preview(&cwd, "feat", Some("rel-local"), "merge").unwrap();
    assert_eq!(pv["targetHasUpstream"], false);
    assert!(pv["targetUpstream"].is_null());
    assert_eq!(pv["hasRemote"], false);

    // Once a real remote is added, pushing `rel-local` must push to `origin`, NOT `.` (which would overwrite `main`)
    let main_before = git_ok(&repo, &["rev-parse", "refs/heads/main"]).unwrap();
    let bare_str = remote_bare.to_string_lossy().to_string();
    run(&["remote", "add", "origin", &bare_str]);
    let pushed = push_with(&cwd, None, Some("rel-local"), false, false).unwrap();
    assert_eq!(pushed["remote"], "origin");
    assert_eq!(git_ok(&repo, &["rev-parse", "refs/heads/main"]).unwrap(), main_before);
    let rel_oid = git_ok(&repo, &["rev-parse", "refs/heads/rel-local"]).unwrap();
    assert_eq!(git_ok(&remote_bare, &["rev-parse", "refs/heads/rel-local"]).unwrap(), rel_oid);
}

#[test]
fn non_conflict_checked_out_merge_failure_surfaces_real_git_error() {
    let d = tempfile::tempdir().unwrap();
    let repo = d.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let run = |a: &[&str]| assert!(git(&repo, a).unwrap().status.success(), "{a:?}");
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "t@t"]);
    run(&["config", "user.name", "t"]);
    run(&["config", "commit.gpgsign", "false"]);
    std::fs::write(repo.join("a.txt"), "v1\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "init"]);

    // Create an orphan branch with unrelated history
    run(&["checkout", "--orphan", "orphan-br"]);
    run(&["rm", "-rf", "."]);
    std::fs::write(repo.join("orphan.txt"), "o1\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "orphan init"]);
    run(&["checkout", "-q", "main"]);

    let cwd = repo.to_string_lossy().to_string();
    for (squash, keep) in [(false, false), (false, true), (true, false), (true, true)] {
        let err = merge_with(&cwd, "orphan-br", None, squash, None, keep).unwrap_err();
        let app_key = err
            .downcast_ref::<AppError>()
            .and_then(|a| a.detail.as_ref())
            .map(|d| d.key.as_str());
        assert_ne!(app_key, Some("git.mergeConflictAborted"), "non-conflict failure must not be misclassified as conflict");
        assert!(
            err.to_string().to_ascii_lowercase().contains("unrelated"),
            "expected real git error, got: {err}"
        );
    }

    // Non-conflict failure 2: pre-merge-commit hook rejects a clean non-FF merge after MERGE_HEAD is written
    run(&["checkout", "-qb", "feat-clean"]);
    std::fs::write(repo.join("feat.txt"), "f1\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "feat commit"]);
    run(&["checkout", "-qb", "release", "main"]);
    std::fs::write(repo.join("rel.txt"), "r1\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "rel commit"]);
    run(&["checkout", "-q", "main"]);
    std::fs::write(repo.join("main2.txt"), "m2\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-qm", "main commit"]);

    let hook_path = repo.join(".git").join("hooks").join("pre-merge-commit");
    std::fs::write(&hook_path, "#!/bin/sh\necho hook_rejected_merge >&2\nexit 1\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&hook_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&hook_path, perms).unwrap();
    }
    for keep in [false, true] {
        let err = merge_with(&cwd, "feat-clean", None, false, None, keep).unwrap_err();
        let app_key = err
            .downcast_ref::<AppError>()
            .and_then(|a| a.detail.as_ref())
            .map(|d| d.key.as_str());
        assert_ne!(app_key, Some("git.mergeConflictAborted"), "hook rejection must not be misclassified as conflict");
        assert!(
            err.to_string().contains("hook_rejected_merge"),
            "expected hook error output, got: {err}"
        );
        assert!(git_ok(&repo, &["status", "--porcelain"]).unwrap().trim().is_empty(), "working tree must stay clean after hook failure");
        assert!(active_conflict_op(&repo).is_none(), "MERGE_HEAD must be cleared after hook failure");
    }
    let _ = std::fs::remove_file(&hook_path);

    // Non-conflict failure 3: commit.gpgsign=true signing failure on unchecked-out target fallback path
    // must surface the real error, leave the working tree clean, and restore main repo back to `main`.
    run(&["config", "commit.gpgsign", "true"]);
    run(&["config", "gpg.program", "nonexistent-gpg-binary-for-test"]);
    for squash in [false, true] {
        let err = merge_with(&cwd, "feat-clean", Some("release"), squash, Some("squash msg"), false).unwrap_err();
        let app_key = err
            .downcast_ref::<AppError>()
            .and_then(|a| a.detail.as_ref())
            .map(|d| d.key.as_str());
        assert_ne!(app_key, Some("git.mergeConflictAborted"), "gpg failure must not be misclassified as conflict");
        assert_eq!(
            git_ok(&repo, &["symbolic-ref", "--short", "HEAD"]).unwrap().trim(),
            "main",
            "main repo must be restored back to original branch after fallback failure"
        );
        assert!(
            git_ok(&repo, &["status", "--porcelain"]).unwrap().trim().is_empty(),
            "main repo working tree must stay clean after fallback failure (squash={squash})"
        );
        assert!(active_conflict_op(&repo).is_none(), "no leftover merge/squash metadata after fallback failure");
    }
}
