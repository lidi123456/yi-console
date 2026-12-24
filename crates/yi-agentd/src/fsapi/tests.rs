use super::grep_replace::{expand, parse_replace, preserve_case};
use super::notebook::{detach_notebook_outputs, MAX_NOTEBOOK_READ, MAX_SINGLE_OUTPUT_BYTES};
use super::search_index::score;
use super::tree_read::{sniff_image, MAX_READ};
use super::write_upload::{normalize_windows_shell_path, windows_reveal_fallback_parent};
use super::*;
use serde_json::{json, Value};
use std::collections::HashMap;
use yi_proto::{error_codes, AppError};

#[test]
fn sniff_images() {
    assert_eq!(sniff_image(b"\x89PNG\r\n\x1a\nxxxx"), Some("image/png"));
    assert_eq!(sniff_image(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("image/jpeg"));
    assert_eq!(sniff_image(b"GIF89a.."), Some("image/gif"));
    assert_eq!(sniff_image(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
    assert_eq!(sniff_image("\u{feff}  <?xml version=\"1.0\"?>\n<svg xmlns=…>".as_bytes()), Some("image/svg+xml"));
    assert_eq!(sniff_image(b"-----BEGIN OPENSSH PRIVATE KEY-----"), None);
    assert_eq!(sniff_image(b"<?xml version=\"1.0\"?><project/>"), None);
    assert_eq!(sniff_image(b""), None);
}

#[test]
fn strict_image_read() {
    let dir = std::env::temp_dir().join(format!("ah-img-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let png = dir.join("a.png");
    std::fs::write(&png, b"\x89PNG\r\n\x1a\n0123").unwrap();
    let key = dir.join("id_rsa");
    std::fs::write(&key, b"-----BEGIN OPENSSH PRIVATE KEY-----").unwrap();
    let r = read_image(png.to_str().unwrap(), true, true).unwrap();
    assert_eq!(r["mimeType"], "image/png");
    assert_eq!(r["size"], 12);
    assert!(r.get("base64").is_none());
    let r = read_image(png.to_str().unwrap(), true, false).unwrap();
    assert!(r["base64"].as_str().unwrap().len() > 0);
    assert!(read_image(key.to_str().unwrap(), true, false).is_err());
    assert!(read_image(key.to_str().unwrap(), true, true).is_err());
    // The file panel's original calls aren't checked
    assert!(read_image(key.to_str().unwrap(), false, false).is_ok());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn fuzzy_score() {
    assert!(score("src/hub.rs", "hub").unwrap() > score("src/github/x.rs", "hub").unwrap());
    assert!(score("app/src/store.ts", "ass").is_some());
    assert!(score("app/src/store.ts", "zz").is_none());
}

#[test]
fn write_rejects_changed_file() {
    let d = tempfile::tempdir().unwrap();
    let f = d.path().join("a.txt");
    let p = f.to_str().unwrap();
    let r = write(p, "abc", None, None, false).unwrap();
    let (t, n) = (r["modified"].as_i64().unwrap(), r["size"].as_u64().unwrap());
    // Same mtime but a different size (changed within the same millisecond, or the change preserved mtime) must be stopped too
    std::fs::write(&f, "abcdef").unwrap();
    let mtime_now = mtime(&std::fs::metadata(&f).unwrap());
    assert!(write(p, "x", Some(mtime_now), Some(n), false).is_err());
    assert!(write(p, "x", Some(t - 1), Some(6), false).is_err());
    write(p, "x", Some(mtime_now), Some(6), false).unwrap();
    assert_eq!(std::fs::read_to_string(&f).unwrap(), "x");
}

#[test]
fn grep_finds_lines() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join("a.txt"), "hello World\nfoo bar\nworldwide\n").unwrap();
    std::fs::write(d.path().join("b.bin"), b"world\0\0").unwrap();
    let root = d.path().display().to_string();
    let o = |cs, ww, regex| GrepOpts { case_sensitive: cs, whole_word: ww, regex, ..Default::default() };
    let r = grep(&root, "world", &o(false, false, false), 10).unwrap();
    let hits = r["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0]["line"], 1);
    assert_eq!(hits[0]["col"], 6);
    let r = grep(&root, "world", &o(false, true, false), 10).unwrap();
    assert_eq!(r["hits"].as_array().unwrap().len(), 1);
    let r = grep(&root, "World", &o(true, false, false), 10).unwrap();
    assert_eq!(r["hits"].as_array().unwrap().len(), 1);
    // Literal mode escapes regex syntax; regex mode reports the matched length
    assert_eq!(grep(&root, "o.b", &o(false, false, false), 10).unwrap()["hits"].as_array().unwrap().len(), 0);
    let r = grep(&root, "o+ b", &o(false, false, true), 10).unwrap();
    assert_eq!(r["hits"][0]["col"], 1);
    assert_eq!(r["hits"][0]["len"], 4);
    assert!(grep(&root, "(", &o(false, false, true), 10).is_err());
}

#[test]
fn grep_lists_every_match_and_whole_words() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join("a.txt"), "a a xa a_ a\n").unwrap();
    let root = d.path().display().to_string();
    let o = GrepOpts { whole_word: true, ..Default::default() };
    let r = grep(&root, "a", &o, 10).unwrap();
    let cols: Vec<u64> = r["hits"][0]["matches"].as_array().unwrap().iter().map(|m| m[0].as_u64().unwrap()).collect();
    assert_eq!(cols, [0, 2, 10]);
    assert!(r["stat"]["a.txt"][1].as_u64() == Some(12));
}

#[test]
fn replace_patterns_and_case() {
    let c = regex::Regex::new(r"(\w+)-(\w+)").unwrap().captures("foo-bar").unwrap();
    assert_eq!(expand(&parse_replace(r"$2_$1 $& $$ $9 \U$1\E!\n"), &c), "bar_foo foo-bar $ $9 FOO!\n");
    assert_eq!(expand(&parse_replace(r"\u$1"), &c), "Foo");
    assert_eq!(preserve_case("FOO", "bar"), "BAR");
    assert_eq!(preserve_case("foo", "Bar"), "bar");
    assert_eq!(preserve_case("Foo", "bar"), "Bar");
    assert_eq!(preserve_case("Foo-Bar", "baz-qux"), "Baz-Qux");
    assert_eq!(preserve_case("fOO", "bar"), "bar");
}

#[test]
fn replace_keeps_bytes_and_checks_stat() {
    let d = tempfile::tempdir().unwrap();
    let f = d.path().join("a.txt");
    std::fs::write(&f, "\u{feff}foo x\r\nfoo foo\r\nend").unwrap();
    let root = d.path().display().to_string();
    let o = GrepOpts { replace: Some("bar".into()), ..Default::default() };
    let r = grep(&root, "foo", &o, 100).unwrap();
    assert_eq!(r["hits"][1]["matches"][1], json!([4, 3, "foo", "bar"]));
    let st = (r["stat"]["a.txt"][0].as_i64().unwrap(), r["stat"]["a.txt"][1].as_u64().unwrap());
    // Only the listed matches (line 2, column 4 and line 1, column 1 after the BOM)
    let file = |only: Option<Vec<(usize, usize)>>, stat| ReplaceFile { path: "a.txt".into(), stat, only, content: None };
    let out = replace(&root, "foo", &o, &[file(Some(vec![(2, 4), (1, 1)]), Some(st))], false).unwrap();
    assert_eq!(out["files"][0]["count"], 2);
    assert_eq!(std::fs::read_to_string(&f).unwrap(), "\u{feff}bar x\r\nfoo bar\r\nend");
    // A stat that doesn't match the file on disk: skipped, file untouched
    let out = replace(&root, "foo", &o, &[file(None, Some((st.0, st.1 + 1)))], false).unwrap();
    assert_eq!(out["skipped"][0]["reason"], "File was modified after search");
    assert_eq!(out["skipped"][0]["reasonDetail"]["key"], "fs.modifiedAfterSearch");
    // Dry run on a draft
    let draft = ReplaceFile { path: "a.txt".into(), stat: None, only: None, content: Some("foo\n".into()) };
    let out = replace(&root, "foo", &o, &[draft], true).unwrap();
    assert_eq!(out["files"][0]["after"], "bar\n");
    assert_eq!(std::fs::read_to_string(&f).unwrap(), "\u{feff}bar x\r\nfoo bar\r\nend");
    // Regex groups
    let o = GrepOpts { regex: true, replace: Some("<$1>".into()), ..Default::default() };
    replace(&root, r"(o+)", &o, &[file(None, None)], false).unwrap();
    assert_eq!(std::fs::read_to_string(&f).unwrap(), "\u{feff}bar x\r\nf<oo> bar\r\nend");
}

#[test]
fn read_flags_non_utf8() {
    let d = tempfile::tempdir().unwrap();
    let (gbk, utf) = (d.path().join("gbk.txt"), d.path().join("utf.txt"));
    std::fs::write(&gbk, b"\xc4\xe3\xba\xc3\n").unwrap(); // GBK-encoded CJK bytes
    std::fs::write(&utf, "你好\r\n").unwrap();
    assert_eq!(read(&gbk.display().to_string(), false).unwrap()["notUtf8"], true);
    let r = read(&utf.display().to_string(), false).unwrap();
    assert_eq!(r["notUtf8"], false);
    assert_eq!(r["content"], "你好\r\n");
}

#[test]
fn rename_refuses_existing_but_allows_case_change() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = (d.path().join("a.txt"), d.path().join("b.txt"));
    std::fs::write(&a, "1").unwrap();
    std::fs::write(&b, "2").unwrap();
    assert!(rename(&a.display().to_string(), &b.display().to_string()).is_err());
    let up = d.path().join("A.txt");
    rename(&a.display().to_string(), &up.display().to_string()).unwrap();
    let names: Vec<String> = std::fs::read_dir(d.path()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into()).collect();
    assert!(names.contains(&"A.txt".to_string()), "{names:?}");
}

#[test]
fn grep_include_exclude() {
    let d = tempfile::tempdir().unwrap();
    for f in ["src/a.ts", "src/deep/b.ts", "lib/c.ts", "src/d.rs", "docs/src/e.ts"] {
        let p = d.path().join(f);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, "needle\n").unwrap();
    }
    let root = d.path().display().to_string();
    let files = |inc: &str, exc: &str| {
        let o = GrepOpts { include: inc.into(), exclude: exc.into(), ..Default::default() };
        let r = grep(&root, "needle", &o, 100).unwrap();
        let mut v: Vec<String> = r["hits"].as_array().unwrap().iter().map(|h| h["path"].as_str().unwrap().to_string()).collect();
        v.sort();
        v
    };
    assert_eq!(files("*.rs", ""), ["src/d.rs"]);
    assert_eq!(files("src", ""), ["docs/src/e.ts", "src/a.ts", "src/d.rs", "src/deep/b.ts"]);
    assert_eq!(files("./src", "**/deep"), ["src/a.ts", "src/d.rs"]);
    assert_eq!(files("src/*.{ts,rs}", ""), ["docs/src/e.ts", "src/a.ts", "src/d.rs"]);
    assert_eq!(files("", "src, lib"), Vec::<String>::new());
    assert_eq!(files("", "*.ts"), ["src/d.rs"]);
}

#[cfg(unix)]
#[test]
fn read_raw_stays_inside_root() {
    let d = tempfile::tempdir().unwrap();
    let (site, secret) = (d.path().join("site"), d.path().join("secret.txt"));
    std::fs::create_dir_all(site.join("css")).unwrap();
    std::fs::write(&secret, "key").unwrap();
    std::fs::write(site.join("css/a.css"), "body{}").unwrap();
    std::os::unix::fs::symlink(&secret, site.join("x.txt")).unwrap();
    std::os::unix::fs::symlink(d.path(), site.join("up")).unwrap();
    std::os::unix::fs::symlink(site.join("css/a.css"), site.join("b.css")).unwrap();
    let root = site.to_str().unwrap();
    let rd = |rel: &str| read_raw(site.join(rel).to_str().unwrap(), Some(root));
    assert!(rd("css/a.css").is_ok());
    // Links pointing inside the directory are fine
    assert!(rd("b.css").is_ok());
    // Files pointing outside, or paths through directories pointing outside, are refused
    assert!(rd("x.txt").is_err());
    assert!(rd("up/secret.txt").is_err());
    assert!(read_raw(secret.to_str().unwrap(), Some(root)).is_err());
    // The root itself being a link works as usual
    let link_root = d.path().join("site-link");
    std::os::unix::fs::symlink(&site, &link_root).unwrap();
    let p = link_root.join("css/a.css");
    assert!(read_raw(p.to_str().unwrap(), Some(link_root.to_str().unwrap())).is_ok());
}

#[test]
fn upload_and_read_raw() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("sub/x.bin").display().to_string();
    upload(&p, "AAEC", false).unwrap();
    assert!(upload(&p, "AAEC", false).is_err());
    assert_eq!(read_raw(&p, None).unwrap()["base64"], "AAEC");
}

#[test]
fn search_walk() {
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(d.path().join("src/a")).unwrap();
    std::fs::create_dir_all(d.path().join("node_modules/x")).unwrap();
    std::fs::write(d.path().join("src/a/main.rs"), "").unwrap();
    std::fs::write(d.path().join("node_modules/x/main.js"), "").unwrap();
    let r = search(&d.path().display().to_string(), "main", 10).unwrap();
    let paths: Vec<&str> = r.as_array().unwrap().iter().map(|v| v["path"].as_str().unwrap()).collect();
    assert_eq!(paths, vec!["src/a/main.rs"]);
}

#[test]
fn delete_file_and_dirs() {
    let d = tempfile::tempdir().unwrap();
    let f1 = d.path().join("f1.txt");
    let f2 = d.path().join("f2.txt");
    std::fs::write(&f1, "1").unwrap();
    std::fs::write(&f2, "2").unwrap();
    delete(&f1.display().to_string(), false).unwrap();
    delete(&f2.display().to_string(), true).unwrap();
    assert!(!f1.exists() && !f2.exists());

    let empty = d.path().join("empty");
    std::fs::create_dir(&empty).unwrap();
    delete(&empty.display().to_string(), false).unwrap();
    assert!(!empty.exists());

    let nested = d.path().join("nested/sub");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(nested.join("a.txt"), "a").unwrap();
    let err = delete(&d.path().join("nested").display().to_string(), false).unwrap_err();
    assert!(err.to_string().contains("not empty"), "{err}");
    assert!(nested.join("a.txt").exists());

    delete(&d.path().join("nested").display().to_string(), true).unwrap();
    assert!(!d.path().join("nested").exists());

    #[cfg(unix)]
    assert!(delete("/", true).is_err());
    #[cfg(windows)]
    assert!(delete(r"C:\", true).is_err());

    #[cfg(unix)]
    {
        let target = d.path().join("real-target");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("keep.txt"), "keep").unwrap();
        let link = d.path().join("link-dir");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        delete(&link.display().to_string(), true).unwrap();
        assert!(std::fs::symlink_metadata(&link).is_err());
        assert!(target.join("keep.txt").exists());
    }
}

#[test]
fn list_sorts_dirs_first_and_follows_symlink() {
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(d.path().join("z_dir")).unwrap();
    std::fs::write(d.path().join("a_file.txt"), "hi").unwrap();
    std::fs::write(d.path().join("B_file.txt"), "hello").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(d.path().join("z_dir"), d.path().join("a_link_dir")).unwrap();
    let res = list(&d.path().display().to_string(), false).unwrap();
    let entries = res["entries"].as_array().unwrap();
    let names: Vec<(&str, bool)> = entries
        .iter()
        .map(|e| (e["name"].as_str().unwrap(), e["isDir"].as_bool().unwrap()))
        .collect();
    #[cfg(unix)]
    assert_eq!(
        names,
        vec![("a_link_dir", true), ("z_dir", true), ("a_file.txt", false), ("B_file.txt", false)]
    );
    #[cfg(not(unix))]
    assert_eq!(names, vec![("z_dir", true), ("a_file.txt", false), ("B_file.txt", false)]);
}

#[test]
fn grep_fast_path_and_replace() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join("one.txt"), "alpha beta\nfoo bar foo\n").unwrap();
    std::fs::write(d.path().join("two.txt"), "unrelated text\n").unwrap();
    let root = d.path().display().to_string();
    let o = GrepOpts { whole_word: true, ..Default::default() };
    let res = grep(&root, "foo", &o, 50).unwrap();
    let hits = res["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["path"], "one.txt");
    assert_eq!(hits[0]["matches"].as_array().unwrap().len(), 2);

    let ro = GrepOpts { regex: true, replace: Some("$1_X".into()), ..Default::default() };
    let rres = grep(&root, "(foo)", &ro, 50).unwrap();
    let m = rres["hits"][0]["matches"].as_array().unwrap();
    assert_eq!(m[0][3], "foo_X");
}

#[test]
fn grep_regex_line_anchors_lf_and_crlf() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join("lf.txt"), "before\nfoo\nxfoo\nfoox\nafter\n").unwrap();
    std::fs::write(d.path().join("crlf.txt"), "one\r\nfoo\r\nfoo \r\ntwo\r\n").unwrap();
    let root = d.path().display().to_string();
    let o = GrepOpts { regex: true, ..Default::default() };
    let res = grep(&root, "^foo$", &o, 50).unwrap();
    let hits = res["hits"].as_array().unwrap();
    let mut got: Vec<(&str, u64)> = hits
        .iter()
        .map(|h| (h["path"].as_str().unwrap(), h["line"].as_u64().unwrap()))
        .collect();
    got.sort();
    assert_eq!(got, vec![("crlf.txt", 2), ("lf.txt", 2)]);
}

#[test]
fn read_if_changed_short_circuits_on_matching_stat() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("doc.txt");
    let ps = p.display().to_string();
    std::fs::write(&p, "hello\n").unwrap();
    let first = read_if_changed(&ps, false, None).unwrap();
    assert_eq!(first["content"], "hello\n");
    let modified = first["modified"].as_i64().unwrap();
    let size = first["size"].as_u64().unwrap();

    let same = read_if_changed(&ps, false, Some((modified, size))).unwrap();
    assert_eq!(same["unchanged"], true);
    assert!(same.get("content").is_none());

    std::fs::write(&p, "hello world!\n").unwrap();
    let changed = read_if_changed(&ps, false, Some((modified, size))).unwrap();
    assert!(changed.get("unchanged").is_none());
    assert_eq!(changed["content"], "hello world!\n");
}

#[test]
fn read_flags_trailing_incomplete_utf8_when_not_truncated() {
    let d = tempfile::tempdir().unwrap();
    let latin = d.path().join("latin1.txt");
    std::fs::write(&latin, b"caf\xe9").unwrap();
    let r = read(&latin.display().to_string(), false).unwrap();
    assert_eq!(r["truncated"], false);
    assert_eq!(r["binary"], false);
    assert_eq!(r["notUtf8"], true);

    let cut_seq = d.path().join("cut.txt");
    std::fs::write(&cut_seq, b"hello\xe4\xb8").unwrap();
    let r2 = read(&cut_seq.display().to_string(), false).unwrap();
    assert_eq!(r2["truncated"], false);
    assert_eq!(r2["notUtf8"], true);

    // Large valid UTF-8 file where MAX_READ lands mid-character: truncated=true, notUtf8=false
    let big_valid = d.path().join("big-utf8.txt");
    let mut bytes = vec![b'a'; (MAX_READ as usize) - 1];
    bytes.extend_from_slice("中".as_bytes());
    bytes.extend_from_slice(b"tail");
    std::fs::write(&big_valid, &bytes).unwrap();
    let r3 = read(&big_valid.display().to_string(), false).unwrap();
    assert_eq!(r3["truncated"], true);
    assert_eq!(r3["notUtf8"], false);

    // Large file ending in invalid trailing UTF-8 read with tail=true: truncated=true, notUtf8=true
    let big_bad_tail = d.path().join("big-bad-tail.txt");
    let mut tail_bytes = vec![b'a'; (MAX_READ as usize) + 16];
    tail_bytes.extend_from_slice(b"\xe9");
    std::fs::write(&big_bad_tail, &tail_bytes).unwrap();
    let r4 = read(&big_bad_tail.display().to_string(), true).unwrap();
    assert_eq!(r4["truncated"], true);
    assert_eq!(r4["notUtf8"], true);
}

#[test]
fn write_create_only_and_deleted_conflict_checks() {
    let d = tempfile::tempdir().unwrap();
    let f = d.path().join("item.txt");
    let p = f.to_str().unwrap();

    let created = write(p, "v1", None, None, true).unwrap();
    let m1 = created["modified"].as_i64().unwrap();
    let s1 = created["size"].as_u64().unwrap();
    assert!(write(p, "v2", None, None, true).is_err());

    // External deletion must reject expected conflict write, but allow unconditional overwrite
    std::fs::remove_file(&f).unwrap();
    let err = write(p, "resurrect", Some(m1), Some(s1), false).unwrap_err();
    assert!(err.to_string().contains("modified on disk"), "{err}");
    assert!(!f.exists());

    write(p, "overwrite", None, None, false).unwrap();
    assert_eq!(std::fs::read_to_string(&f).unwrap(), "overwrite");

    #[cfg(unix)]
    {
        let target = d.path().join("missing-target.txt");
        let link = d.path().join("dangling.txt");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(write(link.to_str().unwrap(), "x", None, None, true).is_err());
        assert!(!target.exists());
    }
}

#[test]
fn grep_long_line_respects_limit_and_overrides_support_single_match_replace() {
    let d = tempfile::tempdir().unwrap();
    let long_line = "a ".repeat(50_000);
    std::fs::write(d.path().join("min.js"), &long_line).unwrap();
    std::fs::write(d.path().join("draft.txt"), "disk line\n").unwrap();
    let root = d.path().display().to_string();

    let started = std::time::Instant::now();
    let r = grep(&root, "a", &GrepOpts::default(), 25).unwrap();
    assert!(started.elapsed().as_secs() < 2);
    assert_eq!(r["truncated"], true);
    let hits = r["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["matches"].as_array().unwrap().len(), 25);

    let mut overrides = HashMap::new();
    overrides.insert("draft.txt".to_string(), "alpha foo\nbeta foo\ngamma foo\n".to_string());
    let o = GrepOpts { replace: Some("BAR".into()), overrides, ..Default::default() };
    let gr = grep(&root, "foo", &o, 50).unwrap();
    let draft_hits = gr["hits"].as_array().unwrap();
    assert_eq!(draft_hits.len(), 3);
    assert!(gr["stat"].get("draft.txt").is_none());

    let draft = ReplaceFile {
        path: "draft.txt".into(),
        stat: None,
        only: Some(vec![(2, 5)]),
        content: Some("alpha foo\nbeta foo\ngamma foo\n".into()),
    };
    let out = replace(&root, "foo", &GrepOpts { replace: Some("BAR".into()), ..Default::default() }, &[draft], true).unwrap();
    assert_eq!(out["files"][0]["count"], 1);
    assert_eq!(out["files"][0]["after"], "alpha foo\nbeta BAR\ngamma foo\n");

    // Stale coordinate against draft must skip rather than mis-replace
    let stale = ReplaceFile {
        path: "draft.txt".into(),
        stat: None,
        only: Some(vec![(2, 99)]),
        content: Some("alpha foo\nbeta foo\ngamma foo\n".into()),
    };
    let stale_out = replace(&root, "foo", &GrepOpts { replace: Some("BAR".into()), ..Default::default() }, &[stale], true).unwrap();
    assert_eq!(stale_out["files"].as_array().unwrap().len(), 0);
    assert_eq!(stale_out["skipped"][0]["reason"], "File was modified after search");
    assert_eq!(stale_out["skipped"][0]["reasonDetail"]["key"], "fs.modifiedAfterSearch");
}

#[test]
fn replace_rejects_traversal_absolute_and_symlink_escape() {
    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let outside = tmp.path().join("outside.txt");
    std::fs::write(&outside, "secret foo\n").unwrap();
    let root = workspace.display().to_string();

    let opts = GrepOpts { replace: Some("BAR".into()), ..Default::default() };
    let trav = ReplaceFile { path: "../outside.txt".into(), stat: None, only: None, content: None };
    let abs = ReplaceFile { path: outside.display().to_string(), stat: None, only: None, content: None };
    let res = replace(&root, "foo", &opts, &[trav, abs], false).unwrap();
    assert_eq!(res["files"].as_array().unwrap().len(), 0);
    assert_eq!(res["skipped"].as_array().unwrap().len(), 2);
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "secret foo\n");

    // Valid in-workspace replace returns a non-verbatim `abs` path (no Windows `\\?\` prefix)
    let inside = workspace.join("ok.txt");
    std::fs::write(&inside, "hello foo\n").unwrap();
    let ok_file = ReplaceFile { path: "ok.txt".into(), stat: None, only: None, content: None };
    let res_ok = replace(&root, "foo", &opts, &[ok_file], false).unwrap();
    assert_eq!(res_ok["files"].as_array().unwrap().len(), 1);
    let returned_abs = res_ok["files"][0]["abs"].as_str().unwrap();
    assert!(
        !returned_abs.starts_with(r"\\?\"),
        "replace() must strip Windows verbatim prefix from abs: {returned_abs}"
    );

    #[cfg(unix)]
    {
        let link = workspace.join("escape.txt");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let sym = ReplaceFile { path: "escape.txt".into(), stat: None, only: None, content: None };
        let res_sym = replace(&root, "foo", &opts, &[sym], false).unwrap();
        assert_eq!(res_sym["files"].as_array().unwrap().len(), 0);
        assert_eq!(res_sym["skipped"].as_array().unwrap().len(), 1);
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "secret foo\n");
    }
}

#[test]
fn read_media_validates_magic_bytes_and_reads_ranges() {
    use base64::Engine;
    let tmp = tempfile::tempdir().unwrap();
    let mp4 = tmp.path().join("demo.mp4");
    let mut payload = b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00isommp41".to_vec();
    payload.extend_from_slice(b"VIDEO_BODY_0123456789");
    std::fs::write(&mp4, &payload).unwrap();

    let secret = tmp.path().join("fake.mp4");
    std::fs::write(&secret, b"-----BEGIN OPENSSH PRIVATE KEY-----\n").unwrap();

    let mp4_path = mp4.display().to_string();
    let secret_path = secret.display().to_string();

    // Strict magic-byte check rejects secret masquerading as .mp4
    assert!(read_media(&secret_path, "video", true, true, None, None).is_err());
    assert!(read_media(&secret_path, "html", true, true, None, None).is_err());

    // Probe reports rangeSupported + size + mimeType
    let probed = read_media(&mp4_path, "video", true, true, None, None).unwrap();
    assert_eq!(probed["rangeSupported"], true);
    assert_eq!(probed["size"], payload.len() as u64);
    assert_eq!(probed["mimeType"], "video/mp4");

    // Exact bounded 2-byte Range probe (Safari/AVFoundation style)
    let first2 = read_media(&mp4_path, "video", true, false, Some(0), Some(2)).unwrap();
    let b2 = base64::engine::general_purpose::STANDARD
        .decode(first2["base64"].as_str().unwrap())
        .unwrap();
    assert_eq!(b2, &payload[..2]);

    // Mid-file slice
    let mid = read_media(&mp4_path, "video", true, false, Some(24), Some(10)).unwrap();
    let bmid = base64::engine::general_purpose::STANDARD
        .decode(mid["base64"].as_str().unwrap())
        .unwrap();
    assert_eq!(bmid, b"VIDEO_BODY");

    // read_raw_range enforces root containment
    let root_dir = tmp.path().join("root");
    std::fs::create_dir_all(&root_dir).unwrap();
    let inside = root_dir.join("clip.bin");
    std::fs::write(&inside, b"0123456789abcdef").unwrap();
    let slice = read_raw_range(&inside.display().to_string(), Some(&root_dir.display().to_string()), 4, 6).unwrap();
    let dec = base64::engine::general_purpose::STANDARD
        .decode(slice["base64"].as_str().unwrap())
        .unwrap();
    assert_eq!(dec, b"456789");
    assert!(read_raw_range(&mp4_path, Some(&root_dir.display().to_string()), 0, 4).is_err());
}

#[test]
fn notebook_read_detaches_large_outputs_and_preserves_max_read() {
    assert_eq!(MAX_READ, 1024 * 1024);

    let tmp = tempfile::tempdir().unwrap();
    let non_nb = tmp.path().join("notes.json");
    std::fs::write(&non_nb, "{}").unwrap();
    let ext_err = read_notebook(&non_nb.display().to_string(), None).unwrap_err();
    let ext_app = ext_err.downcast_ref::<AppError>().unwrap();
    assert_eq!(ext_app.code, error_codes::INVALID_PARAMS);
    assert_eq!(ext_app.key(), Some("fs.invalidNotebookPath"));

    let big_png = "A".repeat(400);
    let big_svg = format!("<svg>{}</svg>", "B".repeat(400));
    let big_stream = "line\n".repeat(100);
    let big_tb = vec!["frame".repeat(80), "boom".repeat(40)];
    let nb = json!({
        "nbformat": 4,
        "nbformat_minor": 5,
        "metadata": {},
        "cells": [
            {
                "cell_type": "code",
                "id": "cell-0",
                "source": ["print('hi')"],
                "metadata": {},
                "outputs": [
                    {
                        "output_type": "display_data",
                        "data": {
                            "text/plain": "small",
                            "image/png": big_png,
                            "image/svg+xml": big_svg
                        },
                        "metadata": {}
                    },
                    {
                        "output_type": "stream",
                        "name": "stdout",
                        "text": big_stream
                    },
                    {
                        "output_type": "error",
                        "ename": "ValueError",
                        "evalue": "bad",
                        "traceback": big_tb
                    }
                ]
            }
        ]
    });
    let nb_path = tmp.path().join("demo.ipynb");
    std::fs::write(&nb_path, serde_json::to_string_pretty(&nb).unwrap()).unwrap();

    let res = read_notebook(&nb_path.display().to_string(), Some(200)).unwrap();
    assert_eq!(res["detachedCount"], 4);
    assert_eq!(res["truncated"], false);
    let etag = res["etag"].as_str().unwrap();
    let (_ms, hash_prefix) = etag.split_once(':').unwrap();
    assert_eq!(hash_prefix.len(), 16);

    let skinny: Value = serde_json::from_str(res["content"].as_str().unwrap()).unwrap();
    let outs = skinny["cells"][0]["outputs"].as_array().unwrap();
    assert_eq!(outs[0]["data"]["text/plain"], "small");
    let png_ref = &outs[0]["data"]["image/png"]["__yiOutputRef"];
    assert_eq!(png_ref["id"], "c0-o0-image_png");
    assert_eq!(png_ref["mime"], "image/png");
    assert_eq!(png_ref["sha256"].as_str().unwrap().len(), 64);
    assert!(png_ref["bytes"].as_u64().unwrap() > 400);

    let svg_ref = &outs[0]["data"]["image/svg+xml"]["__yiOutputRef"];
    assert_eq!(svg_ref["id"], "c0-o0-image_svg_xml");
    assert_eq!(svg_ref["mime"], "image/svg+xml");

    let stream_ref = &outs[1]["text"]["__yiOutputRef"];
    assert_eq!(stream_ref["id"], "c0-o1-stream_stdout");
    assert_eq!(stream_ref["mime"], "stream/stdout");

    let tb_ref = &outs[2]["traceback"]["__yiOutputRef"];
    assert_eq!(tb_ref["id"], "c0-o2-error_traceback");
    assert_eq!(tb_ref["mime"], "error/traceback");

    // Passing max_inline_output_bytes = Some(0) disables detachment (full raw JSON)
    let full = read_notebook(&nb_path.display().to_string(), Some(0)).unwrap();
    assert_eq!(full["detachedCount"], 0);
    assert!(!full["content"].as_str().unwrap().contains("__yiOutputRef"));

    // Already-detached __yiOutputRef values must be skipped by detach_notebook_outputs (no double-wrapping)
    let mut already_skinny = skinny.clone();
    assert_eq!(detach_notebook_outputs(&mut already_skinny, 10).unwrap(), 0);
}

#[test]
fn notebook_read_output_enforces_etag_sha256_and_size_limit() {
    let tmp = tempfile::tempdir().unwrap();
    let nb_path = tmp.path().join("fetch.ipynb");
    let big_png = "Z".repeat(512);
    let nb = json!({
        "nbformat": 4,
        "nbformat_minor": 5,
        "metadata": {},
        "cells": [{
            "cell_type": "code",
            "source": [],
            "metadata": {},
            "outputs": [{
                "output_type": "display_data",
                "data": { "image/png": big_png },
                "metadata": {}
            }]
        }]
    });
    std::fs::write(&nb_path, serde_json::to_string(&nb).unwrap()).unwrap();
    let path_str = nb_path.display().to_string();

    let read_res = read_notebook(&path_str, Some(100)).unwrap();
    let etag = read_res["etag"].as_str().unwrap().to_string();
    let skinny: Value = serde_json::from_str(read_res["content"].as_str().unwrap()).unwrap();
    let ref_obj = &skinny["cells"][0]["outputs"][0]["data"]["image/png"]["__yiOutputRef"];
    let ref_id = ref_obj["id"].as_str().unwrap();
    let sha = ref_obj["sha256"].as_str().unwrap();

    let fetched = read_notebook_output(&path_str, ref_id, Some(&etag), Some(sha)).unwrap();
    assert_eq!(fetched["refId"], ref_id);
    assert_eq!(fetched["mime"], "image/png");
    assert_eq!(fetched["value"], big_png);
    assert_eq!(fetched["sha256"], sha);
    assert_eq!(fetched["etag"], etag);

    // Case-insensitive & trimmed expectedSha256 must succeed
    let upper_sha = format!("  {}  ", sha.to_ascii_uppercase());
    let fetched_upper = read_notebook_output(&path_str, ref_id, Some(&etag), Some(&upper_sha)).unwrap();
    assert_eq!(fetched_upper["value"], big_png);

    // Etag mismatch -> CONFLICT with fs.modifiedConflict
    let etag_err = read_notebook_output(&path_str, ref_id, Some("0:deadbeefdeadbeef"), Some(sha))
        .unwrap_err();
    let etag_app = etag_err.downcast_ref::<AppError>().unwrap();
    assert_eq!(etag_app.code, error_codes::CONFLICT);
    assert_eq!(etag_app.key(), Some("fs.modifiedConflict"));

    // sha256 mismatch -> CONFLICT with fs.modifiedConflict
    let sha_err = read_notebook_output(&path_str, ref_id, Some(&etag), Some("0000"))
        .unwrap_err();
    let sha_app = sha_err.downcast_ref::<AppError>().unwrap();
    assert_eq!(sha_app.code, error_codes::CONFLICT);
    assert_eq!(sha_app.key(), Some("fs.modifiedConflict"));

    // Missing refId -> NOT_FOUND with fs.notebookOutputNotFound + refId param
    let missing_err = read_notebook_output(&path_str, "c9-o9-image_png", Some(&etag), None)
        .unwrap_err();
    let missing_app = missing_err.downcast_ref::<AppError>().unwrap();
    assert_eq!(missing_app.code, error_codes::NOT_FOUND);
    assert_eq!(missing_app.key(), Some("fs.notebookOutputNotFound"));
    assert_eq!(
        missing_app.detail.as_ref().unwrap().params["refId"],
        "c9-o9-image_png"
    );

    // Single output > 10 MiB inside a < 20 MiB notebook -> fs.notebookOutputTooLarge + limitMb=10
    let huge_path = tmp.path().join("huge-out.ipynb");
    let huge_payload = "X".repeat(MAX_SINGLE_OUTPUT_BYTES + 1024);
    let huge_nb = json!({
        "nbformat": 4,
        "nbformat_minor": 5,
        "metadata": {},
        "cells": [{
            "cell_type": "code",
            "source": [],
            "metadata": {},
            "outputs": [{
                "output_type": "display_data",
                "data": { "image/png": huge_payload },
                "metadata": {}
            }]
        }]
    });
    std::fs::write(&huge_path, serde_json::to_string(&huge_nb).unwrap()).unwrap();
    let huge_err = read_notebook_output(
        &huge_path.display().to_string(),
        "c0-o0-image_png",
        None,
        None,
    )
    .unwrap_err();
    let huge_app = huge_err.downcast_ref::<AppError>().unwrap();
    assert_eq!(huge_app.code, error_codes::INVALID_PARAMS);
    assert_eq!(huge_app.key(), Some("fs.notebookOutputTooLarge"));
    assert_eq!(huge_app.detail.as_ref().unwrap().params["limitMb"], 10);
}

#[test]
fn notebook_write_rehydrates_reordered_and_duplicated_cells_and_rejects_missing_refs() {
    let tmp = tempfile::tempdir().unwrap();
    let nb_path = tmp.path().join("edit.ipynb");
    let big_png = "PNGDATA_".repeat(80);
    let big_stream = "STDOUT_LINE\n".repeat(40);
    let original = json!({
        "nbformat": 4,
        "nbformat_minor": 5,
        "metadata": {},
        "cells": [
            {
                "cell_type": "code",
                "id": "orig-0",
                "source": ["x = 1"],
                "metadata": {},
                "outputs": [
                    {
                        "output_type": "display_data",
                        "data": { "image/png": big_png },
                        "metadata": {}
                    },
                    {
                        "output_type": "stream",
                        "name": "stdout",
                        "text": big_stream
                    }
                ]
            }
        ]
    });
    std::fs::write(&nb_path, serde_json::to_string_pretty(&original).unwrap()).unwrap();
    let path_str = nb_path.display().to_string();

    let read_res = read_notebook(&path_str, Some(100)).unwrap();
    let etag = read_res["etag"].as_str().unwrap().to_string();
    let mut skinny: Value = serde_json::from_str(read_res["content"].as_str().unwrap()).unwrap();

    // Reorder by inserting a Markdown cell at index 0, and duplicate the code cell at index 2
    // with a renumbered ref id (exercising both `(id, sha256)` hit and `sha256` fallback).
    let orig_cell = skinny["cells"][0].clone();
    let mut dup_cell = orig_cell.clone();
    dup_cell["id"] = json!("dup-2");
    dup_cell["outputs"][0]["data"]["image/png"]["__yiOutputRef"]["id"] = json!("c2-o0-image_png");
    let upper_png_sha = dup_cell["outputs"][0]["data"]["image/png"]["__yiOutputRef"]["sha256"]
        .as_str()
        .unwrap()
        .to_ascii_uppercase();
    dup_cell["outputs"][0]["data"]["image/png"]["__yiOutputRef"]["sha256"] = json!(upper_png_sha);
    skinny["cells"] = json!([
        { "cell_type": "markdown", "id": "md-top", "source": ["# Heading"], "metadata": {} },
        orig_cell,
        dup_cell,
    ]);

    // Stale etag must fail with CONFLICT + fs.modifiedConflict
    let stale_err = write_notebook(
        &path_str,
        &serde_json::to_string(&skinny).unwrap(),
        Some("0:stale000000000000"),
    )
    .unwrap_err();
    let stale_app = stale_err.downcast_ref::<AppError>().unwrap();
    assert_eq!(stale_app.code, error_codes::CONFLICT);
    assert_eq!(stale_app.key(), Some("fs.modifiedConflict"));

    // Save with valid etag succeeds and losslessly rehydrates both cells
    let saved = write_notebook(
        &path_str,
        &serde_json::to_string(&skinny).unwrap(),
        Some(&etag),
    )
    .unwrap();
    let new_etag = saved["etag"].as_str().unwrap().to_string();
    assert_ne!(new_etag, etag);

    let disk_raw = std::fs::read_to_string(&nb_path).unwrap();
    assert!(
        !disk_raw.contains("__yiOutputRef"),
        "saved notebook on disk must never contain __yiOutputRef placeholders"
    );
    let disk_doc: Value = serde_json::from_str(&disk_raw).unwrap();
    assert_eq!(disk_doc["cells"].as_array().unwrap().len(), 3);
    assert_eq!(disk_doc["cells"][1]["outputs"][0]["data"]["image/png"], big_png);
    assert_eq!(disk_doc["cells"][1]["outputs"][1]["text"], big_stream);
    assert_eq!(disk_doc["cells"][2]["outputs"][0]["data"]["image/png"], big_png);
    assert_eq!(disk_doc["cells"][2]["outputs"][1]["text"], big_stream);

    // Empty-id __yiOutputRef must be rejected even if sha256 matches an existing output
    let mut empty_id = skinny.clone();
    empty_id["cells"][1]["outputs"][0]["data"]["image/png"]["__yiOutputRef"]["id"] = json!("   ");
    let empty_id_err = write_notebook(
        &path_str,
        &serde_json::to_string(&empty_id).unwrap(),
        Some(&new_etag),
    )
    .unwrap_err();
    let empty_id_app = empty_id_err.downcast_ref::<AppError>().unwrap();
    assert_eq!(empty_id_app.code, error_codes::CONFLICT);
    assert_eq!(empty_id_app.key(), Some("fs.invalidNotebook"));
    assert_eq!(std::fs::read_to_string(&nb_path).unwrap(), disk_raw);

    // Unresolvable __yiOutputRef must fail with CONFLICT + fs.invalidNotebook and leave disk untouched
    let mut bad = skinny.clone();
    bad["cells"][1]["outputs"][0]["data"]["image/png"]["__yiOutputRef"]["sha256"] =
        json!("ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff");
    let missing_ref_err = write_notebook(
        &path_str,
        &serde_json::to_string(&bad).unwrap(),
        Some(&new_etag),
    )
    .unwrap_err();
    let missing_app = missing_ref_err.downcast_ref::<AppError>().unwrap();
    assert_eq!(missing_app.code, error_codes::CONFLICT);
    assert_eq!(missing_app.key(), Some("fs.invalidNotebook"));
    assert_eq!(std::fs::read_to_string(&nb_path).unwrap(), disk_raw);

    // Verbatim preservation when no outputs contain __yiOutputRef (and non-output metadata key is allowed)
    let custom_raw = "{\"nbformat\":4,\"cells\":[{\"cell_type\":\"markdown\",\"source\":[],\"metadata\":{\"note\":{\"__yiOutputRef\":\"literal\"}}}]}";
    let verb = write_notebook(&path_str, custom_raw, Some(&new_etag)).unwrap();
    assert_eq!(std::fs::read_to_string(&nb_path).unwrap(), custom_raw);
    assert!(verb["etag"].as_str().is_some());

    // Notebook exceeding 20 MiB fails with fs.notebookTooLarge + limitMb=20
    let oversized = " ".repeat(MAX_NOTEBOOK_READ as usize + 1);
    let size_err = write_notebook(&path_str, &oversized, None).unwrap_err();
    let size_app = size_err.downcast_ref::<AppError>().unwrap();
    assert_eq!(size_app.code, error_codes::INVALID_PARAMS);
    assert_eq!(size_app.key(), Some("fs.notebookTooLarge"));
    assert_eq!(size_app.detail.as_ref().unwrap().params["limitMb"], 20);
}

#[test]
fn notebook_rehydrate_budget_reorder_sha_fallback_and_long_filename() {
    let tmp = tempfile::tempdir().unwrap();
    // ri-35: long filename (~210 bytes) must not fail atomic write with ENAMETOOLONG
    let long_name = format!("{}.ipynb", "a".repeat(200));
    let nb_path = tmp.path().join(&long_name);
    let path_str = nb_path.display().to_string();

    let big_img = "B".repeat(3 * 1024 * 1024);
    let nb = json!({
        "nbformat": 4,
        "nbformat_minor": 5,
        "metadata": {},
        "cells": [
            {
                "id": "cell-0",
                "cell_type": "code",
                "execution_count": 1,
                "metadata": {},
                "source": ["plot()\n"],
                "outputs": [{
                    "output_type": "display_data",
                    "metadata": {},
                    "data": { "image/png": big_img }
                }]
            }
        ]
    });
    std::fs::write(&nb_path, serde_json::to_string(&nb).unwrap()).unwrap();

    let read_res = read_notebook(&path_str, Some(64 * 1024)).unwrap();
    let etag = read_res["etag"].as_str().unwrap().to_string();
    let skinny: Value = serde_json::from_str(read_res["content"].as_str().unwrap()).unwrap();
    let ref_obj = skinny["cells"][0]["outputs"][0]["data"]["image/png"].clone();
    let ref_id = ref_obj["__yiOutputRef"]["id"].as_str().unwrap().to_string();
    let ref_sha = ref_obj["__yiOutputRef"]["sha256"].as_str().unwrap().to_string();

    // ri-1: duplicating 3 MiB ref 8 times (>20 MiB) must fail early with fs.notebookTooLarge
    let mut bomb_cells = Vec::new();
    for i in 0..8 {
        bomb_cells.push(json!({
            "id": format!("c{i}"),
            "cell_type": "code",
            "execution_count": i + 1,
            "metadata": {},
            "source": ["x\n"],
            "outputs": [{
                "output_type": "display_data",
                "metadata": {},
                "data": { "image/png": ref_obj.clone() }
            }]
        }));
    }
    let bomb_err = write_notebook(
        &path_str,
        &serde_json::to_string(&json!({ "nbformat": 4, "nbformat_minor": 5, "metadata": {}, "cells": bomb_cells })).unwrap(),
        Some(&etag),
    )
    .unwrap_err();
    assert_eq!(
        bomb_err.downcast_ref::<AppError>().unwrap().key(),
        Some("fs.notebookTooLarge")
    );

    // ri-9: prepend a cell so the output moves from c0 -> c1, save, then fetch using old ref_id + sha256
    let mut reordered = skinny.clone();
    reordered["cells"].as_array_mut().unwrap().insert(
        0,
        json!({ "id": "md-0", "cell_type": "markdown", "metadata": {}, "source": ["# Prepended\n"] }),
    );
    let saved = write_notebook(
        &path_str,
        &serde_json::to_string(&reordered).unwrap(),
        Some(&etag),
    )
    .unwrap();
    let new_etag = saved["etag"].as_str().unwrap().to_string();

    let fetched = read_notebook_output(
        &path_str,
        &format!("  {ref_id}  "),
        Some(&new_etag),
        Some(&ref_sha),
    )
    .expect("read_notebook_output must fall back to sha256 match after cell reorder");
    assert_eq!(fetched["sha256"], ref_sha);
    assert_eq!(fetched["value"], big_img);
}

#[cfg(unix)]
#[test]
fn notebook_symlink_safety_and_unix_permissions_preserved() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let real_nb = tmp.path().join("real.ipynb");
    let initial = "{\"nbformat\":4,\"cells\":[]}\n";
    std::fs::write(&real_nb, initial).unwrap();
    std::fs::set_permissions(&real_nb, std::fs::Permissions::from_mode(0o640)).unwrap();

    let link_nb = tmp.path().join("link.ipynb");
    std::os::unix::fs::symlink(&real_nb, &link_nb).unwrap();

    // Reading & writing through a valid .ipynb symlink preserves the symlink AND target permissions
    let r = read_notebook(&link_nb.display().to_string(), None).unwrap();
    let etag = r["etag"].as_str().unwrap();
    let updated = "{\"nbformat\":4,\"cells\":[{\"cell_type\":\"markdown\",\"source\":[\"# hi\"],\"metadata\":{}}]}\n";
    write_notebook(&link_nb.display().to_string(), updated, Some(etag)).unwrap();

    assert!(
        std::fs::symlink_metadata(&link_nb).unwrap().file_type().is_symlink(),
        "write_notebook must update the resolved target and never replace the symlink itself"
    );
    assert_eq!(std::fs::read_to_string(&real_nb).unwrap(), updated);
    assert_eq!(
        std::fs::metadata(&real_nb).unwrap().permissions().mode() & 0o777,
        0o640,
        "atomic write must preserve existing Unix file permissions"
    );

    // Symlink pointing to a non-.ipynb target must be rejected on both read and write
    let secret = tmp.path().join("secret.txt");
    std::fs::write(&secret, "{\"nbformat\":4,\"cells\":[]}\n").unwrap();
    let evil_link = tmp.path().join("evil.ipynb");
    std::os::unix::fs::symlink(&secret, &evil_link).unwrap();

    let read_evil = read_notebook(&evil_link.display().to_string(), None).unwrap_err();
    assert_eq!(
        read_evil.downcast_ref::<AppError>().unwrap().key(),
        Some("fs.invalidNotebookPath")
    );
    let write_evil = write_notebook(&evil_link.display().to_string(), updated, None).unwrap_err();
    assert_eq!(
        write_evil.downcast_ref::<AppError>().unwrap().key(),
        Some("fs.invalidNotebookPath")
    );
    assert_eq!(
        std::fs::read_to_string(&secret).unwrap(),
        "{\"nbformat\":4,\"cells\":[]}\n"
    );

    // Dangling symlink must fail cleanly with NOT_FOUND on both read and write
    let dangling = tmp.path().join("dangling.ipynb");
    std::os::unix::fs::symlink(tmp.path().join("missing.ipynb"), &dangling).unwrap();
    assert_eq!(
        read_notebook(&dangling.display().to_string(), None)
            .unwrap_err()
            .downcast_ref::<AppError>()
            .unwrap()
            .code,
        error_codes::NOT_FOUND
    );
    assert_eq!(
        write_notebook(&dangling.display().to_string(), updated, None)
            .unwrap_err()
            .downcast_ref::<AppError>()
            .unwrap()
            .code,
        error_codes::NOT_FOUND
    );
}

#[cfg(test)]
mod verbatim_tests {
    #[test]
    fn strip() {
        assert_eq!(super::strip_verbatim(r"\\?\D:\git\a"), r"D:\git\a");
        assert_eq!(super::strip_verbatim(r"\\?\C:\foo&bar\a.txt"), r"C:\foo&bar\a.txt");
        assert_eq!(super::strip_verbatim(r"\\?\UNC\srv\share\x"), r"\\srv\share\x");
        assert_eq!(super::strip_verbatim("/home/a"), "/home/a");
    }

    #[test]
    fn normalize_shell_path_and_fallback_parent() {
        assert_eq!(
            super::normalize_windows_shell_path(r"\\?\C:\Users\windows\Downloads\a.zip"),
            r"C:\Users\windows\Downloads\a.zip"
        );
        assert_eq!(
            super::normalize_windows_shell_path("C:/Users/windows/Downloads/a.zip"),
            r"C:\Users\windows\Downloads\a.zip"
        );
        assert_eq!(
            super::normalize_windows_shell_path(r"\\?\UNC\srv\share\dir/a.zip"),
            r"\\srv\share\dir\a.zip"
        );

        assert_eq!(
            super::windows_reveal_fallback_parent(r"C:\Users\windows\Downloads\a.zip").as_deref(),
            Some(r"C:\Users\windows\Downloads")
        );
        assert_eq!(
            super::windows_reveal_fallback_parent(r"D:\a.zip").as_deref(),
            Some(r"D:\")
        );
        assert_eq!(super::windows_reveal_fallback_parent(r"D:\"), None);
        assert_eq!(super::windows_reveal_fallback_parent(r"D:"), None);
        assert_eq!(
            super::windows_reveal_fallback_parent(r"\\srv\share\sub\a.zip").as_deref(),
            Some(r"\\srv\share\sub")
        );
        assert_eq!(
            super::windows_reveal_fallback_parent(r"\\srv\share\a.zip").as_deref(),
            Some(r"\\srv\share")
        );
        assert_eq!(super::windows_reveal_fallback_parent(r"\\srv\share"), None);
        assert_eq!(super::windows_reveal_fallback_parent(r"\\srv\share\"), None);
    }
}
