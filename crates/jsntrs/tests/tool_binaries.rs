use std::process::Command;

#[test]
fn benchmark_reports_results_and_input_errors() {
    let bin = env!("CARGO_BIN_EXE_jsntrs-bench");
    let output = Command::new(bin)
        .args(["-expr", "$sum($)", "-data", "[1,2]", "-n", "2"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"3\n");
    for (args, status, message) in [
        (vec!["-expr", "("], 1, "compile error"),
        (vec!["-expr", "$", "-data", "{"], 1, "input JSON error"),
        (vec!["-expr", "$", "-n", "many"], 2, "invalid -n"),
    ] {
        let output = Command::new(bin).args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(status));
        assert!(String::from_utf8_lossy(&output.stderr).contains(message));
    }
}

#[test]
fn profiler_rejects_invalid_measurements_and_writes_a_valid_profile() {
    let bin = env!("CARGO_BIN_EXE_jsntrs-dhat");
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("dhat-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let valid = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../testdata/datasets/dataset5.json"
    );
    let invalid = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
    for (args, message) in [
        (vec!["parse", "-datafile", invalid], "input JSON error"),
        (
            vec!["eval", "-expr", "$", "-datafile", invalid],
            "input JSON error",
        ),
        (
            vec!["eval", "-expr", "$", "-n", "many", "-datafile", valid],
            "invalid -n",
        ),
        (
            vec!["eval", "-expr", "$error('stop')", "-datafile", valid],
            "evaluation error",
        ),
    ] {
        let output = Command::new(bin)
            .current_dir(&dir)
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&output.stderr).contains(message));
    }
    for args in [
        vec!["parse", "-datafile", valid],
        vec!["eval", "-expr", "$$", "-datafile", valid],
    ] {
        let profile = dir.join("dhat-heap.json");
        if profile.exists() {
            std::fs::remove_file(&profile).unwrap();
        }
        let output = Command::new(bin)
            .current_dir(&dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let profile = std::fs::read(profile).unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&profile).unwrap();
        assert_eq!(parsed["mode"], "rust-heap");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}
