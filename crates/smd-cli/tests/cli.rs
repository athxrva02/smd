use std::{
    fs,
    process::{Command, Output},
};

fn smd(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_smd"))
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn demo_rejects_stale_premise_and_replays_retry() {
    let result = smd(&["demo"]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(json["durable"], false);
    assert_eq!(json["stale_proposal_error"], "STALE_READ");
    assert_eq!(json["retry_replayed"], true);
    assert!(json["runbook"].as_str().unwrap().contains("5 seconds"));
}

#[test]
fn source_reads_preserve_bytes_and_reject_split_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("unicode.md");
    let original = "α\r\nlast\n";
    fs::write(&path, original).unwrap();
    let path_str = path.to_str().unwrap();
    let result = smd(&["read", path_str, "--start", "0", "--end", "9"]);
    assert!(result.status.success());
    assert_eq!(result.stdout, original.as_bytes());
    for (start, end) in [("1", "2"), ("0", "3"), ("10", "11")] {
        assert!(
            !smd(&["read", path_str, "--start", start, "--end", end])
                .status
                .success()
        );
    }
    assert_eq!(fs::read(&path).unwrap(), original.as_bytes());
}

#[test]
fn inspection_is_explicitly_not_a_persistent_authority() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("doc.md");
    fs::write(&path, "# Top\n\n## Child\n\nText\n").unwrap();
    let result = smd(&["inspect", path.to_str().unwrap()]);
    assert!(result.status.success());
    let json: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(json["persistent"], false);
    assert_eq!(json["sections"].as_array().unwrap().len(), 2);
    assert!(
        json["identity_note"]
            .as_str()
            .unwrap()
            .contains("not stable")
    );
}

#[test]
fn doctor_verifies_bundled_sqlite_without_claiming_document_durability() {
    let result = smd(&["doctor"]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(json["document_store_implemented"], false);
    assert_eq!(json["settings"]["journal_mode"], "wal");
    assert_eq!(json["settings"]["synchronous"], 2);
    assert!(json["settings"]["sqlite_version_number"].as_i64().unwrap() >= 3_051_003);
}

#[test]
fn oversized_metadata_is_previewed_explicitly() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("heading.md");
    fs::write(&path, format!("# {}\n", "😀".repeat(10000))).unwrap();
    let result = smd(&["outline", path.to_str().unwrap()]);
    assert!(result.status.success());
    let value: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(value["sections"][0]["title_truncated"], true);
    assert!(value["sections"][0]["title"].as_str().unwrap().len() <= 256);
    assert!(result.stdout.len() < 4096);
}

#[cfg(unix)]
#[test]
fn invalid_utf8_command_is_an_error() {
    use std::os::unix::ffi::OsStringExt;
    let result = Command::new(env!("CARGO_BIN_EXE_smd"))
        .arg(std::ffi::OsString::from_vec(vec![0xff]))
        .output()
        .unwrap();
    assert!(!result.status.success());
}
