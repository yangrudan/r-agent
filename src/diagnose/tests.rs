use super::store::{Hypothesis, Store};
use super::*;
use clap::Parser;
use std::{collections::HashSet, fs};

fn fixture() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let root = store::root(dir.path()).unwrap();
    let case = store::create(
        &root,
        "job".into(),
        "attempt-1".into(),
        "step 42 stopped".into(),
        Some("2026-12-09 10:00 +08:00".into()),
        Some(10000),
    )
    .unwrap();
    let store = Store::open(&root, &case.id).unwrap();
    (dir, store)
}
fn entry(path: PathBuf, kind: Kind, rank: Option<u32>) -> ImportEntry {
    ImportEntry {
        path,
        kind,
        rank,
        host: None,
        captured_at: Some("2026-12-09T10:00:00+08:00".into()),
        group: Some("dp-0".into()),
    }
}
fn hypothesis(id: String) -> Hypothesis {
    Hypothesis {
        cause: "upstream process failure".into(),
        supports: vec![id],
        counters: vec![],
        missing: vec!["peer progress".into()],
        next_check: "collect peer rank logs at step 42".into(),
    }
}

#[test]
fn cli_keeps_generic_prompt_and_parses_diagnose() {
    let c = crate::config::Config::try_parse_from(["R", "hello world"]).unwrap();
    assert_eq!(c.prompt.as_deref(), Some("hello world"));
    assert!(c.command.is_none());
    assert!(crate::config::Config::try_parse_from([
        "R",
        "diagnose",
        "new",
        "--job",
        "j",
        "--run",
        "r",
        "--symptom",
        "hang"
    ])
    .is_ok());
    assert!(crate::config::Config::try_parse_from([
        "R",
        "diagnose",
        "import",
        "c",
        "--run",
        "r",
        "--batch",
        "b",
        "--manifest",
        "x.json"
    ])
    .is_ok());
}

#[test]
fn import_deduplicates_but_preserves_rank_and_batch_identity() {
    let (dir, mut store) = fixture();
    let path = dir.path().join("rank.log");
    fs::write(&path, "timeout\n").unwrap();
    let e = entry(path, Kind::Log, Some(0));
    assert_eq!(store.import("attempt-1", "b", vec![e.clone()]).unwrap(), 1);
    assert_eq!(store.import("attempt-1", "b", vec![e.clone()]).unwrap(), 0);
    let mut other = e.clone();
    other.rank = Some(1);
    assert_eq!(store.import("attempt-1", "b", vec![other]).unwrap(), 1);
    assert_eq!(
        store.import("attempt-1", "next", vec![e.clone()]).unwrap(),
        1
    );
    assert!(store.import("attempt-2", "b", vec![e]).is_err());
    assert_eq!(store.case.materials.len(), 3);
}

#[test]
fn evidence_survives_source_changes_and_new_material_invalidates_hypotheses() {
    let (dir, mut store) = fixture();
    let path = dir.path().join("log.txt");
    fs::write(&path, "step=42\nCUDA out of memory\n").unwrap();
    let e = entry(path.clone(), Kind::Log, Some(0));
    store.import("attempt-1", "b", vec![e.clone()]).unwrap();
    analysis::analyze(&mut store).unwrap();
    let evidence = store
        .case
        .evidence
        .iter()
        .find(|e| e.category == "memory_error")
        .unwrap()
        .clone();
    assert_eq!(evidence.line, 2);
    store.case.hypotheses.push(hypothesis(evidence.id));
    store.save().unwrap();
    fs::write(&path, "rank recovered\n").unwrap();
    let read = analysis::read_evidence(&store, &store.case.materials[0].id, 2, 1).unwrap();
    assert!(read["lines"][0]["text"]
        .as_str()
        .unwrap()
        .contains("out of memory"));
    store.import("attempt-1", "b2", vec![e]).unwrap();
    assert!(store.case.hypotheses.is_empty());
    assert_eq!(store.case.superseded_hypotheses.len(), 1);
    let id = store.case.id.clone();
    let root = store.dir.parent().unwrap().to_path_buf();
    drop(store);
    let store = Store::open(&root, &id).unwrap();
    assert_eq!(store.case.status, "needs_analysis");
    assert!(fs::read_dir(store.dir.join("history")).unwrap().count() >= 3);
}

#[test]
fn scans_report_binary_long_lines_and_tampering_without_false_success() {
    let (dir, mut store) = fixture();
    let binary = dir.path().join("binary");
    fs::write(&binary, [0xff, 0, 0xfe]).unwrap();
    let long = dir.path().join("long");
    fs::write(&long, vec![b'x'; 100_000]).unwrap();
    let altered = dir.path().join("altered");
    fs::write(&altered, "fatal\n").unwrap();
    store
        .import(
            "attempt-1",
            "b",
            vec![
                entry(binary, Kind::Log, None),
                entry(long, Kind::Log, None),
                entry(altered, Kind::Log, Some(2)),
            ],
        )
        .unwrap();
    fs::write(store.blob(&store.case.materials[2]).unwrap(), "okay!\n").unwrap();
    analysis::analyze(&mut store).unwrap();
    assert!(store.case.scans.iter().all(|s| !s.complete));
    assert!(store.case.scans[2]
        .error
        .as_ref()
        .unwrap()
        .contains("SHA-256"));
    assert!(store.case.evidence.is_empty());
    assert_eq!(analysis::summary(&store.case)["unknown_rank_materials"], 2);
}

#[test]
fn stack_clusters_do_not_merge_capture_batches() {
    let (dir, mut store) = fixture();
    let path = dir.path().join("stack.txt");
    fs::write(&path, "#0 0xaaaa in poll()\n#1 0x1234 in ncclAllReduce()\n").unwrap();
    store
        .import(
            "attempt-1",
            "b1",
            vec![
                entry(path.clone(), Kind::Stack, Some(0)),
                entry(path.clone(), Kind::Stack, Some(1)),
            ],
        )
        .unwrap();
    store
        .import("attempt-1", "b2", vec![entry(path, Kind::Stack, Some(2))])
        .unwrap();
    analysis::analyze(&mut store).unwrap();
    let summary = analysis::summary(&store.case);
    let clusters = summary["stack_file_clusters"].as_array().unwrap();
    assert_eq!(clusters.len(), 2);
    assert_eq!(clusters[0]["count"], 2);
    assert!(store.case.hypotheses.is_empty());
    for material in &mut store.case.materials {
        material.captured_at = None;
    }
    assert!(analysis::summary(&store.case)["stack_file_clusters"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[test]
fn rejects_symlinks_paths_locks_and_unknown_citations() {
    let (dir, mut store) = fixture();
    let source = dir.path().join("source");
    fs::write(&source, "fatal\n").unwrap();
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&source, &link).unwrap();
    assert!(store
        .import("attempt-1", "b", vec![entry(link, Kind::Log, None)])
        .is_err());
    let root = store.dir.parent().unwrap();
    assert!(Store::open(root, "../escape").is_err());
    assert!(Store::open(root, &store.case.id).is_err());
    let s = reasoning::Submission {
        hypotheses: vec![hypothesis("e-invented".into())],
        next_checks: vec!["collect stacks".into()],
    };
    assert!(reasoning::validate(&s, &HashSet::new()).is_err());
}

#[test]
fn ten_thousand_rank_index_aggregation_is_bounded() {
    let (dir, mut store) = fixture();
    let path = dir.path().join("stack");
    fs::write(&path, "#0 poll()\n").unwrap();
    store
        .import("attempt-1", "b", vec![entry(path, Kind::Stack, Some(0))])
        .unwrap();
    analysis::analyze(&mut store).unwrap();
    let material = store.case.materials[0].clone();
    let scan = store.case.scans[0].clone();
    for rank in 1..10000 {
        let mut m = material.clone();
        m.id = format!("m-{rank}");
        m.rank = Some(rank);
        let mut s = scan.clone();
        s.material = m.id.clone();
        store.case.materials.push(m);
        store.case.scans.push(s);
    }
    let result = analysis::summary(&store.case);
    assert_eq!(result["identified_ranks"], 10000);
    assert_eq!(result["fully_scanned_ranks"], 10000);
    assert_eq!(result["stack_file_clusters"][0]["count"], 10000);
    assert_eq!(
        result["stack_file_clusters"][0]["sample_materials"]
            .as_array()
            .unwrap()
            .len(),
        8
    );
    assert!(serde_json::to_vec(&result).unwrap().len() < 4096);
}

#[test]
fn scans_large_files_with_explicit_partial_coverage() {
    let (dir, mut store) = fixture();
    let path = dir.path().join("huge");
    let file = fs::File::create(&path).unwrap();
    file.set_len(65 * 1024 * 1024).unwrap();
    store
        .import("attempt-1", "b", vec![entry(path, Kind::Log, Some(0))])
        .unwrap();
    analysis::analyze(&mut store).unwrap();
    assert!(!store.case.scans[0].complete);
    assert_eq!(store.case.scans[0].bytes, 64 * 1024 * 1024);
    assert!(store.case.scans[0].error.as_ref().unwrap().contains("预算"));
}

#[test]
fn late_failure_is_not_crowded_out_by_training_progress() {
    let (dir, mut store) = fixture();
    let path = dir.path().join("long-training.log");
    let mut log = String::new();
    for step in 0..1000 {
        log.push_str(&format!("step={step} NCCL all_reduce\n"));
    }
    log.push_str("2026-12-09T10:05:00+08:00 fatal process exit\n");
    fs::write(&path, log).unwrap();
    store
        .import("attempt-1", "b", vec![entry(path, Kind::Log, Some(0))])
        .unwrap();
    analysis::analyze(&mut store).unwrap();
    let fatal = store
        .case
        .evidence
        .iter()
        .find(|e| e.category == "process_error")
        .unwrap();
    assert_eq!(fatal.line, 1001);
    assert_eq!(
        fatal.timestamp_text.as_deref(),
        Some("2026-12-09T10:05:00+08:00")
    );
    assert!(store.case.evidence.len() <= 32);
    assert!(store.case.evidence.iter().any(|e| e.line == 1000));
}

#[test]
fn last_rank_failure_survives_ten_thousand_rank_sampling() {
    let (dir, mut store) = fixture();
    let normal = dir.path().join("normal.log");
    let fatal = dir.path().join("fatal.log");
    fs::write(&normal, "NCCL waiting\n").unwrap();
    fs::write(&fatal, "fatal rank process exited\n").unwrap();
    store
        .import(
            "attempt-1",
            "b",
            vec![
                entry(normal, Kind::Log, Some(0)),
                entry(fatal, Kind::Log, Some(9999)),
            ],
        )
        .unwrap();
    let first = store.case.materials[0].clone();
    let last = store.case.materials[1].clone();
    store.case.materials = (0..9999)
        .map(|rank| {
            let mut material = first.clone();
            material.id = format!("m-rank-{rank}");
            material.rank = Some(rank);
            material
        })
        .collect();
    store.case.materials.push(last.clone());
    analysis::analyze(&mut store).unwrap();
    assert_eq!(store.case.scans.len(), 10000);
    assert_eq!(analysis::summary(&store.case)["fully_scanned_ranks"], 10000);
    assert!(store.case.evidence.len() <= 10000);
    assert_eq!(store.case.evidence[0].material, last.id);
    assert_eq!(store.case.evidence[0].category, "process_error");
}

#[test]
fn model_reads_parsed_flamegraph_evidence_instead_of_drawing_script() {
    let (dir, mut store) = fixture();
    let path = dir.path().join("capture.svg");
    fs::write(&path, r#"<svg><script>drawing_code_only()</script><title>wait(source.py:42)@0-3|4</title></svg>"#).unwrap();
    store.import("attempt-1", "b", vec![entry(path, Kind::Flamegraph, None)]).unwrap();
    analysis::analyze(&mut store).unwrap();
    let material = store.case.materials[0].id.clone();
    let call = crate::parser::ToolCall {
        kind: "tool_call".into(),
        name: "read_evidence".into(),
        arguments: serde_json::json!({"material":material,"start":1,"lines":10}),
    };
    let mut seen = HashSet::new();
    let (result, finished) = reasoning::execute(&mut store, &call, &mut seen).unwrap();
    assert!(!finished);
    assert_eq!(result["coordinate_system"], "parsed_flamegraph_observation");
    assert_eq!(result["lines"].as_array().unwrap().len(), 1);
    assert!(result["lines"][0]["text"].as_str().unwrap().contains("source.py:42"));
    assert!(!result.to_string().contains("drawing_code_only"));
    assert!(seen.contains(result["lines"][0]["id"].as_str().unwrap()));
    // The CLI's raw evidence reader still exposes the original snapshot.
    assert!(analysis::read_evidence(&store, &material, 1, 1).unwrap().to_string().contains("drawing_code_only"));
}
