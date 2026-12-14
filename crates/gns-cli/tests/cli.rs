//! Command line tests: every example validates, errors name the key, and a
//! short virtual run produces a parsable JSON report.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn gns(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_gns"))
        .args(args)
        .output()
        .expect("run gns")
}

fn examples() -> Vec<PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples");
    let mut v: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "toml"))
        .collect();
    v.sort();
    assert!(v.len() >= 5, "{v:?}");
    v
}

#[test]
fn every_example_checks() {
    for ex in examples() {
        let out = gns(&["check", ex.to_str().unwrap()]);
        assert!(
            out.status.success(),
            "{}: {}",
            ex.display(),
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("routes:"), "{text}");
    }
}

#[test]
fn errors_name_the_key() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    let file = dir.join("bad-link.toml");
    std::fs::write(
        &file,
        "[[host]]\nname = \"a\"\n[[host]]\nname = \"b\"\n\
         [[link]]\na = \"a\"\nb = \"b\"\nrate = \"10mbps\"\n",
    )
    .unwrap();
    let out = gns(&["check", file.to_str().unwrap()]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("link[0].rate"), "{err}");
    assert!(err.contains("bytes per second"), "{err}");
    std::fs::remove_file(&file).unwrap();
}

#[test]
fn virtual_run_json() {
    let ex = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/two-hosts.toml");
    let out = gns(&[
        "run",
        ex.to_str().unwrap(),
        "--virtual",
        "--duration",
        "500ms",
        "--flow",
        "client->server,rate=8mbit,size=1000",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let r = &v["reports"][0];
    // 8 Mbit/s of 1028-byte IP packets for 0.5 s: 486.4, so 487 packets.
    assert_eq!(r["sent"], 487);
    assert_eq!(r["received"], 487);
    assert_eq!(v["mode"], "virtual");
    assert!(v["snapshot"]["links"].is_array());
}

#[test]
fn bad_flow_spec_is_rejected() {
    let ex = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/two-hosts.toml");
    let out = gns(&[
        "run",
        ex.to_str().unwrap(),
        "--virtual",
        "--flow",
        "client->server,speed=1mbit",
    ]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("unknown key 'speed'"), "{err}");
}

#[test]
fn quick_validation_passes() {
    // The model checks only: the real-time comparisons belong to the full
    // `gns validate` run, which needs a quiet machine and a release build.
    let out = gns(&["validate", "--quick", "--no-real-time", "--json"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{text}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["failed"], 0);
    assert!(v["checks"].as_array().unwrap().len() >= 12);
}

#[test]
fn every_example_runs_in_virtual_time() {
    for ex in examples() {
        let out = gns(&[
            "run",
            ex.to_str().unwrap(),
            "--virtual",
            "--duration",
            "500ms",
            "--json",
        ]);
        assert!(
            out.status.success(),
            "{}: {}",
            ex.display(),
            String::from_utf8_lossy(&out.stderr)
        );
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v["mode"], "virtual");
        assert!(v["snapshot"]["links"].is_array());
        // Every example defines built-in flows, and some traffic gets through.
        let reports = v["reports"].as_array().unwrap();
        assert!(!reports.is_empty(), "{}", ex.display());
        assert!(
            reports.iter().any(|r| r["received"].as_u64().unwrap() > 0),
            "{}",
            ex.display()
        );
    }
}
