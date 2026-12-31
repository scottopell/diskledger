//! Snapshot report rendering, with synthetic paths and no scans.
use diskledger::report::{
    compute_candidates_under, compute_diff, compute_top, CandidateKind, CandidateSort,
    CandidatesOpts,
};
use diskledger::store::{GitKind, Row, Snapshot, Store};
use diskledger::util::fmt_ts;
use serde_json::{json, Value};
use std::io;

fn snapshot(rows: &[(&str, u64)]) -> Snapshot {
    let mut s = Snapshot {
        ts: 100,
        total: 1000,
        free: 400,
        ..Snapshot::default()
    };
    for &(path, bytes) in rows {
        s.rows.insert(
            path.into(),
            Row {
                bytes,
                ..Row::default()
            },
        );
    }
    s
}

fn empty_store() -> Store {
    let home = std::env::temp_dir().join(format!("diskledger-no-history-{}", std::process::id()));
    Store::open_at(home)
}

fn text(render: impl FnOnce(&mut Vec<u8>) -> io::Result<()>) -> String {
    let mut buf = Vec::new();
    render(&mut buf).unwrap();
    String::from_utf8(buf).unwrap()
}

fn json_output(render: impl FnOnce(&mut Vec<u8>) -> io::Result<()>) -> Value {
    let output: Value = serde_json::from_str(&text(render)).unwrap();
    assert_eq!(output["source"], "snapshot");
    output
}

#[test]
fn diff_separates_used_space_from_free_space_and_apfs_context() {
    let mut before = snapshot(&[("/dev-project", 100)]);
    before.volume_used = Some(550);
    before.purgeable = Some(60);
    before.apfs_snapshots = Some(2);
    let mut after = before.clone();
    after.ts += 100;
    after.free = 380;
    after.volume_used = Some(562);
    after.rows.get_mut("/dev-project").unwrap().bytes = 90;
    after.purgeable = Some(42);
    after.apfs_snapshots = Some(3);

    // 20 bytes more used = -10 monitored + 8 on siblings + 22 unexplained.
    for (base, cur, sign) in [(&before, &after, 1), (&after, &before, -1)] {
        let rep = compute_diff(base, cur, 1024);
        let j = json_output(|w| rep.render_json(w));
        assert_eq!(j["since"], base.ts);
        assert_eq!(j["now"], cur.ts);
        assert_eq!(j["free_delta"], -20 * sign);
        assert_eq!(j["monitored_delta"], -10 * sign);
        assert_eq!(j["outside_delta"], 30 * sign);
        assert_eq!(j["other_volumes_delta"], 8 * sign);
        assert_eq!(j["unexplained_delta"], 22 * sign);
        let h = text(|w| rep.render_human(w));
        assert!(h.contains(&format!("{} -> {}", fmt_ts(base.ts), fmt_ts(cur.ts))));
        assert!(h.contains(&format!(
            "Unexplained change in space used: {:+}B",
            22 * sign
        )));
        if sign == 1 {
            assert!(h.contains("Free space: 400B -> 380B (-20B)"));
            assert!(h.contains("Monitored folders: -10B"));
            assert!(h.contains("Other APFS volumes (estimated): +8B"));
            assert!(h.contains("purgeable space: 60B -> 42B (-18B)"));
            assert!(h.contains("Local APFS snapshots: 2 -> 3"));
        }
    }

    after.volume_used = None;
    let rep = compute_diff(&before, &after, 0);
    let j = json_output(|w| rep.render_json(w));
    assert!(j["other_volumes_delta"].is_null());
    assert_eq!(j["unexplained_delta"], 30);
    assert!(!text(|w| rep.render_human(w)).contains("Other APFS volumes"));

    before.single_volume = false;
    let rep = compute_diff(&before, &after, 0);
    let j = json_output(|w| rep.render_json(w));
    assert_eq!(j["single_volume"], false);
    assert_eq!(j["unexplained_delta"], Value::Null);
    assert_eq!(j["purgeable_delta"], Value::Null);
    let h = text(|w| rep.render_human(w));
    assert!(h.contains("multiple volumes"));
    assert!(!h.contains("Unexplained") && !h.contains("APFS"));
}

#[test]
fn diff_ranks_by_magnitude_and_keeps_root_notices_outside_the_limit() {
    let base = snapshot(&[("/src", 100), ("/src/a", 70), ("/old", 800)]);
    let cur = snapshot(&[("/src", 100), ("/src/b", 70), ("/new", 900)]);
    let mut rep = compute_diff(&base, &cur, 1);
    let tree = text(|w| rep.render_human(w));
    rep.limit = Some(0);
    assert_eq!(text(|w| rep.render_human(w)), tree);
    assert!(!tree.contains("/src/a"));
    rep.limit = Some(1);
    let h = text(|w| rep.render_human(w));
    assert!(h.contains("/src/a  [gone]") && !h.contains("/src/b"));
    assert!(h.contains("1 omitted") && h.contains("/old") && h.contains("/new"));
    let j = json_output(|w| rep.render_json(w));
    assert_eq!(j["changes"].as_array().unwrap().len(), 1);
    assert_eq!(j["changes"][0]["path"], "/src/a");
    assert_eq!(j["omitted_count"], 1);
    assert_eq!(j["total_count"], 2);
    assert_eq!(j["monitored_delta"], 0);
    assert_eq!(j["not_in_baseline"], json!(["/new"]));
    assert_eq!(j["no_longer_monitored"], json!(["/old"]));
}

#[test]
fn top_filters_before_ranking_and_zero_preserves_the_tree() {
    let s = snapshot(&[
        ("/src", 200),
        ("/src/a", 80),
        ("/src/a/deep", 70),
        ("/src/b", 80),
        ("/src/small", 5),
        ("/src2", 900),
    ]);
    let mut rep = compute_top(&s, 10, 1, Some("/src"));
    let tree = text(|w| rep.render_human(w, 200));
    rep.limit = Some(0);
    assert_eq!(text(|w| rep.render_human(w, 200)), tree);
    assert!(!tree.contains("/src/a"));
    rep.limit = Some(2);
    let j = json_output(|w| rep.render_json(w));
    assert_eq!(j["ts"], s.ts);
    assert_eq!(j["total_count"], 3);
    assert_eq!(j["omitted_count"], 1);
    assert_eq!(j["dirs"][0]["path"], "/src");
    assert_eq!(j["dirs"][1]["path"], "/src/a");
    let h = text(|w| rep.render_human(w, 200));
    assert!(h.contains(&fmt_ts(s.ts)) && h.contains("1 omitted"));
    assert!(h.contains("/src/a") && !h.contains("/src/b"));
    rep.limit = Some(10);
    assert!(text(|w| rep.render_human(w, 200)).contains("/src/b"));
}

#[test]
fn candidates_limit_preserves_scoped_totals_git_origin_and_mixed_notices() {
    let mut s = snapshot(&[
        ("/work", 900),
        ("/work/app", 500),
        ("/work/app/build", 60),
        ("/work/app/target", 80),
        ("/work/app/dist", 120),
        ("/work/app/skip/target", 90),
        ("/work/app/node_modules", 100),
        ("/work/app2/dist", 200),
        ("/work/app2/build", 140),
    ]);
    s.rows.get_mut("/work").unwrap().git_kind = GitKind::Worktree;
    s.rows.get_mut("/work/app2/dist").unwrap().git_kind = GitKind::Repo;
    s.extra_git_repos.insert("/work/app/dist/small-repo".into());
    let store = empty_store();
    for (sort, first) in [
        (CandidateSort::Size, "target"),
        (CandidateSort::Age, "build"), // equal ages: path wins, not size
        (CandidateSort::Score, "build"), // equal sub-MiB scores
    ] {
        let opts = CandidatesOpts {
            sort,
            kind: Some(CandidateKind::Build),
            ignore: vec!["/work/app/skip/".into()],
            ..Default::default()
        };
        let mut rep = compute_candidates_under(&store, &s, &opts, Some("/work/app"));
        rep.limit = Some(1);
        let j = json_output(|w| rep.render_json(w));
        assert_eq!(j["ts"], s.ts);
        assert_eq!(j["total_count"], 2);
        assert_eq!(j["omitted_count"], 1);
        assert_eq!(j["total_bytes"], 140);
        assert_eq!(j["candidates"].as_array().unwrap().len(), 1);
        assert_eq!(j["candidates"][0]["path"], format!("/work/app/{first}"));
        assert_eq!(j["candidates"][0]["origin"], "worktree");
        assert_eq!(j["candidates"][0]["enclosing_repo"], "/work");
        assert_eq!(j["mixed"].as_array().unwrap().len(), 1);
        assert_eq!(j["mixed"][0]["path"], "/work/app/dist");
        let h = text(|w| rep.render_human(w));
        assert!(h.contains(&fmt_ts(s.ts)) && h.contains("140B in total"));
        assert!(h.contains(&format!("/work/app/{first}")) && h.contains("1 omitted"));
        assert!(h.contains("/work/app/dist") && !h.contains("/work/app2"));
        rep.limit = Some(0);
        let j = json_output(|w| rep.render_json(w));
        assert_eq!(j["candidates"].as_array().unwrap().len(), 2);
    }
}

#[test]
fn scope_keeps_promotions_from_ancestors_without_listing_them() {
    let mut s = snapshot(&[
        ("/work/repo/target", 100),
        ("/work/repo/target/out", 50),
        ("/work/Caches", 100),
        ("/work/Caches/tool", 70),
    ]);
    s.extra_git_repos.insert("/work/repo/target/tiny".into());
    let store = empty_store();
    let opts = CandidatesOpts::default();
    for path in ["/work/repo/target/out", "/work/Caches/tool"] {
        let rep = compute_candidates_under(&store, &s, &opts, Some(path));
        assert!(rep.mixed.is_empty());
        assert_eq!(rep.candidates.len(), 1);
        assert_eq!(rep.candidates[0].path, path);
    }
    let rep = compute_candidates_under(&store, &s, &opts, Some("/work"));
    assert_eq!(rep.candidates.len(), 2);
    assert_eq!(rep.mixed.len(), 1);
}

#[test]
fn diff_does_not_attribute_unrelated_or_unavailable_readings() {
    let base = snapshot(&[("/disk-a", 20)]);
    let other = snapshot(&[("/disk-b", 30)]);
    let mut unavailable = base.clone();
    unavailable.total = 0;
    unavailable.free = 0;
    let mut unmeasured = other.clone();
    unmeasured.roots = vec!["/disk-a".into(), "/disk-b".into()];
    for current in [&other, &unavailable, &unmeasured] {
        let report = compute_diff(&base, current, 1);
        let j = json_output(|w| report.render_json(w));
        assert_eq!(j["single_volume"], false);
        for field in ["free_delta", "outside_delta", "unexplained_delta", "other_volumes_delta"] {
            assert_eq!(j.get(field), Some(&Value::Null));
        }
        assert_eq!(j["free_after"].is_null(), current.total == 0);
        assert!(text(|w| report.render_human(w)).contains("not comparable"));
    }
}

#[test]
fn missing_root_measurement_is_not_a_deletion_or_growth() {
    let mut full = snapshot(&[("/a", 20), ("/a/child", 12), ("/b", 50)]);
    full.roots = vec!["/a".into(), "/b".into()];
    let mut partial = snapshot(&[("/b", 50)]);
    partial.roots = full.roots.clone();
    for (base, current) in [(&full, &partial), (&partial, &full)] {
        let report = compute_diff(base, current, 1);
        let j = json_output(|w| report.render_json(w));
        assert_eq!(j["unmeasured_roots"], json!(["/a"]));
        assert_eq!(j["monitored_delta"], 0);
        assert_eq!(j["unexplained_delta"], 0);
        assert_eq!(j["changes"], json!([]));
        let h = text(|w| report.render_human(w));
        assert!(h.contains("excluded from changes: /a"));
        assert!(!h.contains("[gone]") && !h.contains("[new]"));
    }
}
