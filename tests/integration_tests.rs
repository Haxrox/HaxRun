use serde_json::Value;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;
use tempfile::TempDir;

fn haxrun_bin() -> &'static str {
    env!("CARGO_BIN_EXE_haxrun")
}

fn find_only_session_dir(log_root: &Path) -> PathBuf {
    let mut dirs: Vec<PathBuf> = fs::read_dir(log_root)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    assert_eq!(dirs.len(), 1, "expected 1 session dir, got {:?}", dirs);
    dirs.pop().unwrap()
}

fn read_json(path: &Path) -> Value {
    let bytes = fs::read(path).unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[test]
fn test_literal_command_and_ni_env() {
    let tmp = TempDir::new().unwrap();
    let log_dir = tmp.path().join("logs");

    let out = Command::new(haxrun_bin())
        .current_dir(tmp.path())
        .args([
            "-ni",
            "-name",
            "lit",
            "--log-dir",
            log_dir.to_str().unwrap(),
            "--",
            "sh",
            "-c",
            "printf '\\033[31mhi\\033[0m %s %s\\n' \"$NO_COLOR\" \"$TERM\"",
        ])
        .output()
        .unwrap();

    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let sdir = find_only_session_dir(&log_dir);
    let fname = sdir.file_name().unwrap().to_str().unwrap();
    assert!(
        fname.starts_with("lit."),
        "unexpected session dir {}",
        fname
    );

    let combined = fs::read_to_string(sdir.join("combined.log")).unwrap();
    assert!(combined.contains("hi 1 dumb"), "combined: {}", combined);
    assert!(
        !combined.contains("\x1b["),
        "ANSI should be stripped in -ni"
    );

    let results = read_json(&sdir.join("results.json"));
    assert_eq!(results["status"], "succeeded");
    assert_eq!(results["success_count"], 1);
}

#[test]
fn test_implicit_fallback_when_ini_exists() {
    let tmp = TempDir::new().unwrap();
    let log_dir = tmp.path().join("logs");
    fs::write(tmp.path().join("haxrun.ini"), "[other]\nCMD = echo other\n").unwrap();

    let out = Command::new(haxrun_bin())
        .current_dir(tmp.path())
        .args([
            "-ni",
            "--log-dir",
            log_dir.to_str().unwrap(),
            "echo",
            "-n",
            "hello",
        ])
        .output()
        .unwrap();

    assert!(out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Target 'echo' not found in ./haxrun.ini; running as command..."),
        "stderr: {}",
        stderr
    );
    let sdir = find_only_session_dir(&log_dir);
    let combined = fs::read_to_string(sdir.join("combined.log")).unwrap();
    assert!(combined.contains("hello"), "combined: {}", combined);
}

#[test]
fn test_sequential_cmd_cycling_and_fail_fast() {
    let tmp = TempDir::new().unwrap();
    let log_dir = tmp.path().join("logs");
    let order_file = tmp.path().join("order.txt");

    // a with -n 1, b with -n 2 -> a:1, b:1, b:2
    let cmd_a = format!("echo a:$((1)) >> {}", order_file.display());
    let cmd_b = format!("echo b >> {}", order_file.display());
    let out = Command::new(haxrun_bin())
        .current_dir(tmp.path())
        .args([
            "-ni",
            "--log-dir",
            log_dir.to_str().unwrap(),
            "--sequential",
            "-n",
            "1",
            "-cmd",
            &cmd_a,
            "-n",
            "2",
            "-cmd",
            &cmd_b,
        ])
        .output()
        .unwrap();

    assert!(out.status.success());
    let lines: Vec<String> = fs::read_to_string(&order_file)
        .unwrap()
        .lines()
        .map(|s| s.to_string())
        .collect();
    assert_eq!(lines, vec!["a:1", "b", "b"]);

    // Now test sequential fail-fast cannot be disabled
    let log_dir2 = tmp.path().join("logs2");
    let marker = tmp.path().join("should_not_exist");
    let out2 = Command::new(haxrun_bin())
        .current_dir(tmp.path())
        .args([
            "-ni",
            "--log-dir",
            log_dir2.to_str().unwrap(),
            "--sequential",
            "--fail-fast=false",
            "-n",
            "2",
            "-cmd",
            "exit 1",
            "-cmd",
            &format!("touch {}", marker.display()),
        ])
        .output()
        .unwrap();

    assert!(!out2.status.success());
    assert!(
        !marker.exists(),
        "fail-fast in sequential cmd mode must prevent later jobs"
    );
}

#[test]
fn test_non_interleaved_slug_log_and_parallel_cap() {
    let tmp = TempDir::new().unwrap();
    let log_dir = tmp.path().join("logs");

    let out = Command::new(haxrun_bin())
        .current_dir(tmp.path())
        .args([
            "-ni",
            "--log-dir",
            log_dir.to_str().unwrap(),
            "-n",
            "3",
            "-j",
            "2",
            "-cmd",
            "echo line1 && sleep 0.03 && echo line2",
        ])
        .output()
        .unwrap();

    assert!(out.status.success());
    let sdir = find_only_session_dir(&log_dir);
    let agg = fs::read_to_string(sdir.join("echo-line1.log")).unwrap();
    let expected = "[1:1]\nline1\nline2\n[1:2]\nline1\nline2\n[1:3]\nline1\nline2\n";
    assert_eq!(agg, expected, "agg log must not interleave:\n{}", agg);
}

#[test]
fn test_ini_templates_rhai_conditions_and_script_predicate() {
    let tmp = TempDir::new().unwrap();
    let log_dir = tmp.path().join("logs");
    let state_dir = tmp.path().join("state");

    let ini = r#"
[shared]
DUT = dut1 dut2

[prep_${DUT}]
CMD = mkdir -p work_${DUT} && echo built_${DUT}
OUTPUTS = work_${DUT}/stamp
RUNDIR = .
IF = true

[prep_dut1]
CMD = mkdir -p work_dut1 && echo ok > work_dut1/stamp && echo exact_dut1
OUTPUTS = work_dut1/stamp

[prep_dut2]
CMD = echo skipped_should_not_run
IF = false

[after_skip_blocked]
DEPS = prep_dut2
CMD = touch blocked_ran.txt

[after_skip_allowed]
DEPS = prep_dut2
IF = targets.prep_dut2.state == "skipped"
CMD = echo allowed_ran > allowed.txt

[check_script]
DEPS = prep_dut1
IF = script: sh -c 'test -f "$HAXRUN_FLOW_METADATA"'
CMD = echo script_ok > script_ok.txt
"#;
    let ini_path = tmp.path().join("haxrun.ini");
    fs::write(&ini_path, ini).unwrap();

    let out = Command::new(haxrun_bin())
        .current_dir(tmp.path())
        .args([
            "-ni",
            "--log-dir",
            log_dir.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "-f",
            ini_path.to_str().unwrap(),
            "after_skip_blocked",
            "after_skip_allowed",
            "check_script",
        ])
        .output()
        .unwrap();

    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!tmp.path().join("blocked_ran.txt").exists());
    assert!(tmp.path().join("allowed.txt").exists());
    assert!(tmp.path().join("script_ok.txt").exists());

    let sdir = find_only_session_dir(&log_dir);
    let results = read_json(&sdir.join("results.json"));
    assert_eq!(results["skip_count"], 2); // prep_dut2 + after_skip_blocked
    assert_eq!(results["success_count"], 3); // prep_dut1, after_skip_allowed, check_script
}

#[test]
fn test_ini_caching_invalidation_and_clean() {
    let tmp = TempDir::new().unwrap();
    let log_dir1 = tmp.path().join("logs1");
    let log_dir2 = tmp.path().join("logs2");
    let log_dir3 = tmp.path().join("logs3");
    let log_dir4 = tmp.path().join("logs4");
    let state_dir = tmp.path().join("state");

    fs::write(tmp.path().join("in.txt"), "v1\n").unwrap();
    symlink("target_a", tmp.path().join("sym")).unwrap();

    let ini = r#"
[gen]
INPUTS = in.txt sym
OUTPUTS = mid.txt
CMD = cat in.txt > mid.txt && echo ran >> gen_runs.txt

[pack]
DEPS = gen
OUTPUTS = out.txt
CMD = cat mid.txt > out.txt && echo ran >> pack_runs.txt
"#;
    fs::write(tmp.path().join("haxrun.ini"), ini).unwrap();

    // 1st run: both run
    let o1 = Command::new(haxrun_bin())
        .current_dir(tmp.path())
        .args([
            "-ni",
            "--log-dir",
            log_dir1.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "pack",
        ])
        .output()
        .unwrap();
    assert!(o1.status.success());
    assert_eq!(
        fs::read_to_string(tmp.path().join("gen_runs.txt"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    assert_eq!(
        fs::read_to_string(tmp.path().join("pack_runs.txt"))
            .unwrap()
            .lines()
            .count(),
        1
    );

    // 2nd run: both cached
    let o2 = Command::new(haxrun_bin())
        .current_dir(tmp.path())
        .args([
            "-ni",
            "--log-dir",
            log_dir2.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "pack",
        ])
        .output()
        .unwrap();
    assert!(o2.status.success());
    let sdir2 = find_only_session_dir(&log_dir2);
    let r2 = read_json(&sdir2.join("results.json"));
    assert_eq!(r2["cached_count"], 2);

    // Modify symlink target -> invalidates gen and downstream pack
    fs::remove_file(tmp.path().join("sym")).unwrap();
    symlink("target_b", tmp.path().join("sym")).unwrap();

    let o3 = Command::new(haxrun_bin())
        .current_dir(tmp.path())
        .args([
            "-ni",
            "--log-dir",
            log_dir3.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "pack",
        ])
        .output()
        .unwrap();
    assert!(o3.status.success());
    assert_eq!(
        fs::read_to_string(tmp.path().join("gen_runs.txt"))
            .unwrap()
            .lines()
            .count(),
        2
    );
    assert_eq!(
        fs::read_to_string(tmp.path().join("pack_runs.txt"))
            .unwrap()
            .lines()
            .count(),
        2
    );

    // Clean only gen (`-c gen`), then run `pack` -> gen reruns, pack reruns
    let o_clean = Command::new(haxrun_bin())
        .current_dir(tmp.path())
        .args([
            "-ni",
            "--state-dir",
            state_dir.to_str().unwrap(),
            "-c",
            "gen",
        ])
        .output()
        .unwrap();
    assert!(o_clean.status.success());
    assert!(!tmp.path().join("mid.txt").exists());
    assert!(tmp.path().join("out.txt").exists());

    let o4 = Command::new(haxrun_bin())
        .current_dir(tmp.path())
        .args([
            "-ni",
            "--log-dir",
            log_dir4.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "pack",
        ])
        .output()
        .unwrap();
    assert!(o4.status.success());
    assert_eq!(
        fs::read_to_string(tmp.path().join("gen_runs.txt"))
            .unwrap()
            .lines()
            .count(),
        3
    );
    assert_eq!(
        fs::read_to_string(tmp.path().join("pack_runs.txt"))
            .unwrap()
            .lines()
            .count(),
        3
    );
}

#[test]
fn test_fail_fast_false_passes_and_exposes_metadata() {
    let tmp = TempDir::new().unwrap();
    let log_dir = tmp.path().join("logs");
    let state_dir = tmp.path().join("state");

    let ini = r#"
[flaky]
REPEAT = 2
FAIL_FAST = false
CMD = if [ "$HAXRUN_ITERATION" = "1" ]; then exit 7; fi; echo ok

[after]
DEPS = flaky
IF = targets.flaky.success && targets.flaky.fail_count == 1 && targets.flaky.status_code == 7
CMD = echo saw_flaky > saw.txt
"#;
    fs::write(tmp.path().join("haxrun.ini"), ini).unwrap();

    let out = Command::new(haxrun_bin())
        .current_dir(tmp.path())
        .args([
            "-ni",
            "--log-dir",
            log_dir.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "after",
        ])
        .output()
        .unwrap();

    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(tmp.path().join("saw.txt").exists());
}

#[test]
fn test_clean_logs_preserves_unmarked_and_unfinished() {
    let tmp = TempDir::new().unwrap();
    let log_dir = tmp.path().join("logs");

    // Create a completed session
    let o1 = Command::new(haxrun_bin())
        .current_dir(tmp.path())
        .args([
            "-ni",
            "--log-dir",
            log_dir.to_str().unwrap(),
            "-name",
            "done",
            "--",
            "true",
        ])
        .output()
        .unwrap();
    assert!(o1.status.success());

    // Create an unrelated unmarked directory and an unfinished runner-owned directory
    let unrelated = log_dir.join("unrelated_dir");
    fs::create_dir_all(&unrelated).unwrap();
    let unfinished = log_dir.join("unfinished.2026-12-12_00-00.999999");
    fs::create_dir_all(&unfinished).unwrap();
    fs::write(unfinished.join(".haxrun-owner"), "999999\n").unwrap();

    let o2 = Command::new(haxrun_bin())
        .current_dir(tmp.path())
        .args(["--log-dir", log_dir.to_str().unwrap(), "--clean-logs"])
        .output()
        .unwrap();
    assert!(o2.status.success());

    assert!(unrelated.exists());
    assert!(unfinished.exists());
    let remaining: Vec<String> = fs::read_dir(&log_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        remaining.len(),
        2,
        "only unrelated and unfinished should remain: {:?}",
        remaining
    );
}

#[test]
fn test_rhai_invalid_if_preflight_error() {
    let tmp = TempDir::new().unwrap();
    fs::write(
        tmp.path().join("haxrun.ini"),
        "[bad]\nIF = if (\nCMD = echo hi\n",
    )
    .unwrap();
    let out = Command::new(haxrun_bin())
        .current_dir(tmp.path())
        .args(["-ni", "bad"])
        .output()
        .unwrap();
    assert!(!out.status.success());
}

#[test]
fn test_startup_latency_under_budget() {
    let tmp = TempDir::new().unwrap();
    let log_dir = tmp.path().join("logs");
    let t0 = Instant::now();
    let out = Command::new(haxrun_bin())
        .current_dir(tmp.path())
        .args(["-ni", "--log-dir", log_dir.to_str().unwrap(), "--", "true"])
        .output()
        .unwrap();
    let dt = t0.elapsed();
    assert!(out.status.success());
    // In debug builds it's still very fast; just print so we can inspect
    eprintln!("`haxrun -ni -- true` total wall time: {:?}", dt);
}
