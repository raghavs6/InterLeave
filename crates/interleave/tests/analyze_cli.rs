//! `interleave analyze` as a program: no database needed.

use std::process::{Command, Stdio};

/// `interleave analyze | head -1` closes the pipe early. The program must
/// still exit 0 and write candidates.json, not panic on "Broken pipe".
#[test]
fn a_closed_stdout_is_not_a_crash() {
    let dir = std::env::temp_dir().join(format!("interleave-analyze-cli-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("make temp dir");
    let (trace, scenario, out) = (
        dir.join("trace.jsonl"),
        dir.join("scenario.yaml"),
        dir.join("candidates.json"),
    );
    std::fs::write(
        &trace,
        concat!(
            r#"{"seq":1,"request":1,"sql":"SELECT used FROM coupons WHERE code = $1"}"#,
            "\n",
            r#"{"seq":2,"request":1,"sql":"UPDATE coupons SET used = true WHERE code = $1"}"#,
            "\n",
        ),
    )
    .expect("write trace");
    std::fs::write(
        &scenario,
        "version: 1\napp: 127.0.0.1:8000\nrequests:\n- id: 1\n  method: POST\n  path: /redeem\n  \
         headers: []\n  body: ''\n  status: 200\ninvariants: []\n",
    )
    .expect("write scenario");
    // A pipe whose reading end is already closed: any write to it fails.
    let (reader, writer) = std::io::pipe().expect("make a pipe");
    drop(reader);
    let output = Command::new(env!("CARGO_BIN_EXE_interleave"))
        .arg("analyze")
        .arg("--trace")
        .arg(&trace)
        .arg("--scenario")
        .arg(&scenario)
        .arg("--out")
        .arg(&out)
        .stdout(Stdio::from(writer))
        .stderr(Stdio::piped())
        .output()
        .expect("run interleave analyze");
    let wrote = out.exists();
    std::fs::remove_dir_all(&dir).ok();
    assert!(
        output.status.success(),
        "exit {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(wrote, "candidates.json is written before the summary");
}

/// Run in a folder with no recording: the error names the missing file,
/// so the user knows which flag to fix.
#[test]
fn a_missing_file_is_named() {
    let dir =
        std::env::temp_dir().join(format!("interleave-analyze-missing-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("make temp dir");
    std::fs::write(dir.join("trace.jsonl"), "").expect("write an empty trace");
    let output = Command::new(env!("CARGO_BIN_EXE_interleave"))
        .arg("analyze")
        .current_dir(&dir)
        .output()
        .expect("run interleave analyze");
    std::fs::remove_dir_all(&dir).ok();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(stderr.contains("scenario.yaml"), "stderr: {stderr}");
}
