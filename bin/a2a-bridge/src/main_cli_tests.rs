use super::*;
use crate::turn::TurnRunner;
use bridge_core::ports::RichEventSinkFactory as _;

/// Supervise the real synchronous callers in a fresh process, so a regression cannot wedge
/// the test runner and logging starts exactly as it does for a one-shot CLI.
#[cfg(unix)]
fn supervise_runtime_child(mode: &str, dir: &Path) -> std::process::Output {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "cli_tests::runtime_control_child", "--nocapture"])
        .env("RUNTIME_CONTROL_CHILD", mode)
        .env("RUNTIME_CONTROL_DIR", dir)
        .env_remove("RUST_LOG")
        .process_group(0)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let started = std::time::Instant::now();
    loop {
        if child.try_wait().unwrap().is_some() {
            return child.wait_with_output().unwrap();
        }
        if started.elapsed() > Duration::from_secs(38) {
            unsafe {
                libc::kill(-(child.id() as i32), libc::SIGKILL);
            }
            let _ = child.wait();
            // The runtime owns a separate process group. Settle it too on a failed test.
            if let Ok(pids) = std::fs::read_to_string(dir.join("started")) {
                for pid in pids
                    .split_whitespace()
                    .filter_map(|p| p.parse::<i32>().ok())
                {
                    unsafe {
                        libc::kill(-pid, libc::SIGKILL);
                    }
                }
            }
            panic!("{mode} exceeded the supervised runtime budget");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(unix)]
pub(super) fn assert_runtime_group_settled(marker: &Path) {
    let pids: Vec<i32> = std::fs::read_to_string(marker)
        .expect("runtime started")
        .split_whitespace()
        .map(|pid| pid.parse().unwrap())
        .collect();
    let leader = pids[0];
    let until = std::time::Instant::now() + Duration::from_secs(2);
    loop {
        // A container init may defer reaping orphan zombies; they have already terminated.
        let terminated = |pid: i32| {
            let zombie = std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
                stat.split_once(") ")
                    .is_some_and(|(_, rest)| rest.starts_with('Z'))
            });
            zombie || unsafe { libc::kill(pid, 0) } != 0
        };
        #[cfg(target_os = "linux")]
        let group_settled = std::fs::read_dir("/proc")
            .unwrap()
            .filter_map(Result::ok)
            .all(|entry| {
                let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
                    return true;
                };
                let Some((_, rest)) = stat.rsplit_once(") ") else {
                    return true;
                };
                let fields: Vec<_> = rest.split_whitespace().collect();
                fields.get(2).and_then(|id| id.parse::<i32>().ok()) != Some(leader)
                    || fields.first() == Some(&"Z")
            });
        #[cfg(not(target_os = "linux"))]
        let group_settled = unsafe { libc::kill(-leader, 0) } != 0;
        if group_settled
            && pids.iter().all(|pid| terminated(*pid))
            && unsafe { libc::kill(leader, 0) } != 0
        {
            return;
        }
        if std::time::Instant::now() >= until {
            unsafe {
                libc::kill(-leader, libc::SIGKILL);
                for pid in &pids {
                    libc::kill(*pid, libc::SIGKILL);
                }
            }
            panic!("runtime group {leader} survived or its leader was not reaped: {pids:?}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(unix)]
#[test]
fn runtime_control_child() {
    let Ok(mode) = std::env::var("RUNTIME_CONTROL_CHILD") else {
        return;
    };
    bridge_observ::init_stderr();
    let dir = PathBuf::from(std::env::var_os("RUNTIME_CONTROL_DIR").unwrap());
    let runtime = dir.join("runtime").to_string_lossy().into_owned();
    if mode.contains("cleanup") {
        drop(RunEndGuard {
            runtimes: vec![runtime],
            instance_id: "test-run".into(),
        });
    } else if mode == "operator" {
        assert!(matches!(
            operator_observe_container_identity(&runtime, "exact-id"),
            OperatorIdentityObservationV1::Unknown
        ));
    } else {
        let config = dir.join("bridge.toml");
        let mut entry = cr_entry("impl", dir.to_str().unwrap());
        entry.sandbox.as_mut().unwrap().runtime = Some(runtime.clone());
        let snapshot = snap(vec![entry]);
        let owners = recovery_owners(&snapshot, &config, Some((&runtime, "verify-owner")));
        assert_eq!(owners.len(), 2);
        // The runtime fixture keys on the sorted second owner, proving A succeeds before B fails.
        std::fs::write(dir.join("second-owner"), &owners[1].1).unwrap();
        let lease = dir.join("shared.lock");
        // A real unlocked lease file is exactly what a crashed lease holder leaves behind.
        std::fs::File::create(&lease).unwrap();
        recover_orphans(&snapshot, &config, "host", Some((&runtime, "verify-owner")));
        assert!(
            !dir.join("first-container").exists(),
            "first owner must have reaped"
        );
        assert!(
            dir.join("second-container").exists(),
            "timed-out owner must survive"
        );
        assert!(
            lease.exists(),
            "failed sweep lost the shared recovery lease"
        );
        if !mode.starts_with("f169_") {
            assert_runtime_group_settled(&dir.join("started"));
        }
        std::fs::write(dir.join("healthy"), "").unwrap();
        recover_orphans(&snapshot, &config, "host", Some((&runtime, "verify-owner")));
        assert!(
            !dir.join("second-container").exists(),
            "healthy recovery must reap survivor"
        );
        assert!(
            !lease.exists(),
            "healthy recovery must remove the shared lease"
        );
    }
}

#[cfg(unix)]
fn sweep_timeout_case(mode: &str) {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let runtime = dir.path().join("runtime");
    let hang = "sleep 120 & echo \"$$ $!\" > \"$root/started\"; wait";
    let body = if mode == "cleanup-inventory" {
        hang.to_string()
    } else if mode == "cleanup-removal" {
        format!("[ \"$1\" != rm ] && {{ echo exact-id; exit 0; }}\n{hang}")
    } else {
        for name in ["first-container", "second-container"] {
            std::fs::write(dir.path().join(name), "").unwrap();
        }
        // Inventories are stateful: once removed, a container is absent on the next pass.
        format!(
            r#"
if [ "$1" = rm ]; then
    if [ "$3" = second-container ] && [ ! -f "$root/healthy" ] && [ "{mode}" = recovery-removal ]; then
        {hang}
    fi
    rm -f "$root/$3"
    exit 0
fi
case "$*" in
    *"$(cat "$root/second-owner")"*) id=second-container ;;
    *) id=first-container ;;
esac
if [ "$id" = second-container ] && [ ! -f "$root/healthy" ] && [ "{mode}" = recovery-inventory ]; then
    {hang}
fi
[ ! -f "$root/$id" ] || printf '%s\thost\t%s/shared.lock\n' "$id" "$root"
exit 0
"#
        )
    };
    std::fs::write(
        &runtime,
        format!(
            "#!/bin/sh\n[ \"$#\" -eq 0 ] && exit 0\nroot='{}'\n{body}\n",
            dir.path().display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o755)).unwrap();
    warm_up_script(&runtime);
    let out = supervise_runtime_child(mode, dir.path());
    assert!(out.status.success(), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    let diagnostic = if mode.starts_with("cleanup") {
        "run-end container cleanup failed:"
    } else {
        "orphan recovery failed for owner"
    };
    assert!(
        stderr.contains(diagnostic) && stderr.contains("timed out"),
        "{out:?}"
    );
    assert!(
        stderr.contains(if mode.ends_with("inventory") {
            "ps "
        } else {
            "rm -f"
        }),
        "missing failed call: {out:?}"
    );
    assert_runtime_group_settled(&dir.path().join("started"));
}

#[cfg(unix)]
#[test]
fn cleanup_inventory_timeout_is_visible_with_default_logging() {
    sweep_timeout_case("cleanup-inventory");
}

#[cfg(unix)]
#[test]
fn cleanup_removal_timeout_is_visible_with_default_logging() {
    sweep_timeout_case("cleanup-removal");
}

#[cfg(unix)]
#[test]
fn recovery_inventory_timeout_preserves_shared_lease_and_reports_failure() {
    sweep_timeout_case("recovery-inventory");
}

#[cfg(unix)]
#[test]
fn recovery_removal_timeout_preserves_shared_lease_and_reports_failure() {
    sweep_timeout_case("recovery-removal");
}

/// Exercise the ordinary nonzero-status branch without waiting for a runtime timeout. The
/// fixture records actual runtime calls and filesystem effects, so it guards status rejection,
/// diagnostics, recovery lease retention, and continuation after an individual removal error.
#[cfg(unix)]
fn f169_sweep_failure_case(mode: &str) {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let runtime = dir.path().join("runtime");
    if mode == "f169_cleanup_removal" {
        for name in ["failed-id", "later-id"] {
            std::fs::write(dir.path().join(name), "").unwrap();
        }
    } else if mode.starts_with("f169_recovery") {
        for name in ["first-container", "second-container"] {
            std::fs::write(dir.path().join(name), "").unwrap();
        }
    }
    let body = format!(
        r#"
trace="$root/calls"
if [ "$1" = ps ]; then
    printf 'ps:%s\n' "$*" >> "$trace"
    if [ "{mode}" = f169_cleanup_inventory ]; then
        exit 7
    fi
    if [ "{mode}" = f169_cleanup_removal ]; then
        printf 'failed-id\n'
        printf 'later-id\n'
        exit 0
    fi
    case "$*" in
        *"$(cat "$root/second-owner")"*) id=second-container ;;
        *) id=first-container ;;
    esac
    if [ "$id" = second-container ] && [ ! -f "$root/healthy" ] && [ "{mode}" = f169_recovery_inventory ]; then
        exit 7
    fi
    [ ! -f "$root/$id" ] || printf '%s\thost\t%s/shared.lock\n' "$id" "$root"
    exit 0
fi
if [ "$1" = rm ]; then
    printf 'rm:%s %s %s\n' "$1" "$2" "$3" >> "$trace"
    if [ "$3" = failed-id ] && [ "{mode}" = f169_cleanup_removal ]; then
        [ "$#" -eq 3 ] && [ "$2" = -f ] || exit 97
        exit 7
    fi
    if [ "{mode}" = f169_cleanup_removal ]; then
        [ "$#" -eq 3 ] && [ "$2" = -f ] || exit 97
        case "$3" in
            failed-id|later-id) ;;
            *) exit 97 ;;
        esac
    fi
    if [ "$3" = second-container ] && [ ! -f "$root/healthy" ] && [ "{mode}" = f169_recovery_removal ]; then
        exit 7
    fi
    rm -f "$root/$3"
    exit 0
fi
exit 7
"#
    );
    std::fs::write(
        &runtime,
        format!(
            "#!/bin/sh\n[ \"$#\" -eq 0 ] && exit 0\nroot='{}'\n{body}\n",
            dir.path().display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o755)).unwrap();
    warm_up_script(&runtime);
    let out = supervise_runtime_child(mode, dir.path());
    assert!(out.status.success(), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    let calls = std::fs::read_to_string(dir.path().join("calls")).unwrap_or_default();
    let diagnostic = if mode.contains("cleanup") {
        "run-end container cleanup failed:"
    } else {
        "orphan recovery failed for owner"
    };
    let failed_call = match mode {
        "f169_cleanup_inventory" => "ps -aq --filter label=a2a.run=test-run".to_string(),
        "f169_cleanup_removal" => "rm -f failed-id".to_string(),
        "f169_recovery_inventory" => format!(
            "ps -a --filter label=a2a.owner={}",
            std::fs::read_to_string(dir.path().join("second-owner"))
                .unwrap()
                .trim()
        ),
        "f169_recovery_removal" => "rm -f second-container".to_string(),
        _ => unreachable!("unknown #169 sweep fixture mode"),
    };
    assert!(
        stderr.contains(diagnostic)
            && stderr.contains(runtime.to_string_lossy().as_ref())
            && stderr.contains(&failed_call)
            && stderr.contains("exit status: 7"),
        "nonzero runtime status must be reported with its sweep diagnostic: {out:?}"
    );
    assert!(
        calls.contains("ps:"),
        "inventory was not attempted: {calls:?}"
    );

    match mode {
        "f169_cleanup_inventory" => {
            assert!(
                !calls.contains("rm:"),
                "a failed cleanup inventory must not start removals: {calls:?}"
            );
        }
        "f169_cleanup_removal" => {
            assert!(
                    calls
                        == "ps:ps -aq --filter label=a2a.run=test-run\nrm:rm -f failed-id\nrm:rm -f later-id\n",
                    "cleanup must remove only the two inventory IDs in order: {calls:?}"
                );
            assert!(dir.path().join("failed-id").exists());
            assert!(!dir.path().join("later-id").exists());
        }
        "f169_recovery_inventory" | "f169_recovery_removal" => {
            assert!(
                calls.contains("rm:rm -f first-container\n")
                    && calls.contains("rm:rm -f second-container\n"),
                "the healthy recovery pass must remove the retained survivor: {calls:?}"
            );
        }
        _ => unreachable!("unknown #169 sweep fixture mode"),
    }
}

#[cfg(unix)]
#[test]
fn f169_cleanup_inventory_nonzero_is_visible_and_stops_removal() {
    f169_sweep_failure_case("f169_cleanup_inventory");
}

#[cfg(unix)]
#[test]
fn f169_cleanup_removal_nonzero_continues_to_later_ids() {
    f169_sweep_failure_case("f169_cleanup_removal");
}

#[cfg(unix)]
#[test]
fn f169_recovery_inventory_nonzero_preserves_then_recovers_lease() {
    f169_sweep_failure_case("f169_recovery_inventory");
}

#[cfg(unix)]
#[test]
fn f169_recovery_removal_nonzero_preserves_then_recovers_lease() {
    f169_sweep_failure_case("f169_recovery_removal");
}

#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn clone_entry_timeout_kills_runtime_descendants_and_refuses() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let runtime = dir.path().join("runtime");
    let marker = dir.path().join("started");
    std::fs::write(
        &runtime,
        format!(
            "#!/bin/sh\n[ \"$#\" -eq 0 ] && exit 0\nsleep 120 &\necho \"$$ $!\" > '{}'\nwait\n",
            marker.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o755)).unwrap();
    // The no-argument warm-up exits at once; it absorbs first-exec latency (macOS scan, ETXTBSY) so a
    // loaded full-suite run still records the marker before the deadline.
    warm_up_script(&runtime);
    let started = std::time::Instant::now();
    let error = confirm_container_filter_absent(
        runtime.to_str().unwrap(),
        "label=a2a.cwd=test",
        tokio::time::Instant::now() + Duration::from_secs(2),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("cannot query container runtime"));
    assert!(started.elapsed() < Duration::from_secs(10));
    for pid in std::fs::read_to_string(marker)
        .unwrap()
        .split_whitespace()
        .map(|p| p.parse::<i32>().unwrap())
    {
        let settled_by = std::time::Instant::now() + Duration::from_secs(2);
        let alive = loop {
            let zombie = std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| {
                s.split_once(") ")
                    .is_some_and(|(_, rest)| rest.starts_with('Z'))
            });
            let alive = !zombie && unsafe { libc::kill(pid, 0) } == 0;
            if !alive || std::time::Instant::now() >= settled_by {
                break alive;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        if alive {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
        }
        assert!(!alive, "runtime descendant {pid} survived entry timeout");
    }
}

#[cfg(unix)]
#[test]
fn operator_identity_discarded_stderr_is_not_an_eof_dependency() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let runtime = dir.path().join("runtime");
    let marker = dir.path().join("child");
    std::fs::write(&runtime, format!(
            "#!/bin/sh\n[ \"$#\" -eq 0 ] && exit 0\nsleep 60 >&2 &\necho $! > '{}'\nprintf 'exact-id\\t{{\"a2a.managed\":\"1\"}}\\n'\n", marker.display()
        )).unwrap();
    std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o755)).unwrap();
    warm_up_script(&runtime);
    let started = std::time::Instant::now();
    let observation = operator_observe_container_identity(runtime.to_str().unwrap(), "exact-id");
    // Settle the intentionally independent helper before any assertion can unwind this test.
    let pid: i32 = std::fs::read_to_string(marker)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    unsafe {
        libc::kill(pid, libc::SIGKILL);
    }
    assert!(
        matches!(observation, OperatorIdentityObservationV1::Found(_)),
        "{observation:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "discarded stderr delayed identity discovery"
    );

    // A successful fast probe alone passed before runtime calls were bounded. Exercise a
    // hung client and its descendant in a supervised subprocess as well.
    let hanging_dir = tempfile::tempdir().unwrap();
    let hanging = hanging_dir.path().join("runtime");
    std::fs::write(
        &hanging,
        format!(
            "#!/bin/sh\n[ \"$#\" -eq 0 ] && exit 0\nsleep 120 &\necho \"$$ $!\" > '{}'\nwait\n",
            hanging_dir.path().join("started").display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&hanging, std::fs::Permissions::from_mode(0o755)).unwrap();
    warm_up_script(&hanging);
    let out = supervise_runtime_child("operator", hanging_dir.path());
    assert!(out.status.success(), "{out:?}");
    assert_runtime_group_settled(&hanging_dir.path().join("started"));
}

/// Retry `operation` while it fails with `ETXTBSY`, up to 50 attempts 10 ms apart; any other
/// outcome, or the last `ETXTBSY`, is returned unchanged. A test-only copy of `bridge-core`'s
/// helper: a test that writes a script races every other test thread's fork, because a child
/// forked while the write descriptor is open keeps a writable duplicate until its own exec, and
/// the kernel refuses to exec the script meanwhile. The window closes by itself.
fn retry_on_text_file_busy<T>(
    attempts: u32,
    pause: std::time::Duration,
    mut operation: impl FnMut() -> std::io::Result<T>,
) -> std::io::Result<T> {
    let mut attempt = 1;
    loop {
        match operation() {
            Err(error)
                if error.kind() == std::io::ErrorKind::ExecutableFileBusy && attempt < attempts =>
            {
                attempt += 1;
                std::thread::sleep(pause);
            }
            outcome => return outcome,
        }
    }
}

/// Execute a just-written script once with no arguments, retrying `ETXTBSY`, before production
/// code under test executes it. One exec that is not refused proves no writer remains, and none
/// can appear later: the script is never opened for writing again.
#[cfg(unix)]
pub(crate) fn warm_up_script(path: &Path) {
    retry_on_text_file_busy(50, std::time::Duration::from_millis(10), || {
        std::process::Command::new(path).output()
    })
    .expect("warm-up exec of the written script");
}

#[test]
fn text_file_busy_retry_is_bounded_and_retries_only_etxtbsy() {
    use std::io::{Error, ErrorKind};
    let zero = std::time::Duration::ZERO;
    let mut calls = 0;
    let outcome = retry_on_text_file_busy(50, zero, || {
        calls += 1;
        if calls <= 3 {
            Err(Error::from(ErrorKind::ExecutableFileBusy))
        } else {
            Ok(calls)
        }
    });
    assert_eq!(outcome.unwrap(), 4);
    let mut calls = 0;
    let outcome: std::io::Result<()> = retry_on_text_file_busy(7, zero, || {
        calls += 1;
        Err(Error::from(ErrorKind::ExecutableFileBusy))
    });
    assert_eq!(outcome.unwrap_err().kind(), ErrorKind::ExecutableFileBusy);
    assert_eq!(calls, 7);
    let mut calls = 0;
    let outcome: std::io::Result<()> = retry_on_text_file_busy(50, zero, || {
        calls += 1;
        Err(Error::from(ErrorKind::PermissionDenied))
    });
    assert_eq!(outcome.unwrap_err().kind(), ErrorKind::PermissionDenied);
    assert_eq!(calls, 1);
}

#[test]
fn implement_attempt_telemetry_forwards_its_factory_clock() {
    let telemetry = ImplementAttemptTelemetry::new("implement-clock-identity");
    assert!(Arc::ptr_eq(
        &telemetry.factory.clock(),
        &telemetry.monotonic_clock().unwrap(),
    ));
}

#[test]
fn run_workflow_reporting_and_rich_sink_share_attempt_clock() {
    let timing = RunWorkflowAttemptTiming::new("offline-clock-identity");
    assert!(Arc::ptr_eq(&timing.clock, &timing.telemetry.clock()));
    assert!(Arc::ptr_eq(
        &timing.clock,
        &timing
            .rich_sink_factory()
            .monotonic_clock()
            .expect("production workflow rich sink must expose its attempt clock"),
    ));
}

fn write_rollout(dir: &std::path::Path, name: &str, messages: &[&str]) {
    let day = dir
        .join(".git/a2a-bridge/codex-sessions")
        .join("2026")
        .join("08")
        .join("19");
    std::fs::create_dir_all(&day).unwrap();
    let mut body =
        String::from("{\"type\":\"session_meta\",\"payload\":{\"type\":\"session_meta\"}}\n");
    for m in messages {
        body.push_str(&format!(
                "{{\"type\":\"event_msg\",\"payload\":{{\"type\":\"agent_message\",\"message\":\"{m}\"}}}}\n"
            ));
    }
    std::fs::write(day.join(name), body).unwrap();
}

/// Discriminates the defect this exists for: three of implement's four terminals printed only
/// a path, so a deliberate refusal read as a silent no-op and its stated reason was lost.
#[test]
fn last_agent_message_recovers_the_agents_parting_words() {
    let clone = tempfile::tempdir().unwrap();
    write_rollout(
        clone.path(),
        "rollout-a.jsonl",
        &["first thing", "blocked: file absent"],
    );

    assert_eq!(
        last_agent_message(clone.path()).as_deref(),
        Some("blocked: file absent"),
        "must return the LAST agent message, not the first"
    );
}

#[test]
fn last_agent_message_prefers_the_newest_rollout() {
    let clone = tempfile::tempdir().unwrap();
    write_rollout(clone.path(), "rollout-old.jsonl", &["stale"]);
    std::thread::sleep(std::time::Duration::from_millis(1100));
    write_rollout(clone.path(), "rollout-new.jsonl", &["current"]);

    assert_eq!(last_agent_message(clone.path()).as_deref(), Some("current"));
}

/// Losing a transcript must never fail a run: no rollout is a None, not a panic.
#[test]
fn last_agent_message_is_none_without_a_rollout() {
    let clone = tempfile::tempdir().unwrap();
    assert_eq!(last_agent_message(clone.path()), None);
    std::fs::create_dir_all(clone.path().join(".git/a2a-bridge/codex-sessions")).unwrap();
    assert_eq!(
        last_agent_message(clone.path()),
        None,
        "an empty session dir is still None"
    );
}

#[test]
fn last_agent_message_truncates_a_runaway_message() {
    let clone = tempfile::tempdir().unwrap();
    let long = "x".repeat(5000);
    write_rollout(clone.path(), "rollout-long.jsonl", &[&long]);

    let got = last_agent_message(clone.path()).unwrap();
    assert!(
        got.ends_with("… [truncated]"),
        "long messages must be bounded"
    );
    assert!(got.chars().count() < 1300, "bound must actually apply");
}

/// The warm implement container shares ONE agent session across the edit turn and every fix turn,
/// then is removed. Without this mount the rollout lives only at `/root/.codex/sessions` inside
/// the container and dies with it, which is why a `made no changes` run left nothing to diagnose.
#[test]
fn agent_session_capture_binds_the_clone_over_the_container_codex_sessions() {
    let clone = tempfile::tempdir().unwrap();
    let cwd = bridge_core::SessionCwd::parse(&clone.path().to_string_lossy()).unwrap();
    let mut volumes = Vec::new();

    apply_agent_session_capture(&mut volumes, &cwd);

    let spec = volumes
        .iter()
        .find(|v| v.ends_with(":/root/.codex/sessions"))
        .expect("the agent session rollout must be bound out of the container");
    let host = spec.rsplit_once(':').unwrap().0;

    // Under the clone's .git/, so it survives `--rm`, is fetched at hand-off, and never dirties
    // the tree the diff is taken from.
    assert!(
        std::path::Path::new(host).starts_with(clone.path().join(".git")),
        "capture dir must live under the clone's .git/, got {host}"
    );
    assert!(
        std::path::Path::new(host).is_dir(),
        "capture dir must exist before the container starts, or docker creates it root-owned"
    );
}

/// Losing a transcript must never fail a dispatch.
#[test]
fn agent_session_capture_is_skipped_when_the_dir_cannot_be_created() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let cwd = bridge_core::SessionCwd::parse(&file.path().to_string_lossy()).unwrap();
    let mut volumes = Vec::new();

    apply_agent_session_capture(&mut volumes, &cwd);

    assert!(
        volumes.is_empty(),
        "an uncreatable capture dir must skip the mount, not panic or emit a broken spec"
    );
}

/// Discriminates a `storage reap` that defaults to a payload class. This command deletes; an
/// operator who did not name what may reap must get a refusal, not an inference. Asserted BEFORE
/// any config is read, so the refusal cannot depend on a well-formed environment.
#[test]
fn storage_reap_refuses_to_run_without_a_named_payload_class() {
    let e =
        storage_reap_cmd(&["--dry-run".to_string()]).expect_err("a classless reap was accepted");
    let msg = e.to_string();
    assert!(msg.contains("--build-targets"), "unexpected refusal: {msg}");
    assert!(
        msg.contains("no default payload class"),
        "the refusal does not say why: {msg}"
    );
}

/// Discriminates a `storage` dispatcher that silently swallows an unknown verb, and one whose
/// help/usage still advertises `report` as the only action after `reap` landed.
#[test]
fn storage_dispatch_names_both_actions_and_refuses_an_unknown_one() {
    let e = storage_cmd(&["compact".to_string()]).expect_err("unknown action was accepted");
    assert!(e.to_string().contains("report | reap"), "{e}");
    let e = storage_cmd(&[]).expect_err("a bare `storage` was accepted");
    assert!(e.to_string().contains("report | reap"), "{e}");
    assert!(storage_report::STORAGE_USAGE.contains("storage reap --build-targets"));
}

fn operator_test_identity(id: &str) -> bridge_core::reaper::ContainerRuntimeIdentityV1 {
    bridge_core::reaper::ContainerRuntimeIdentityV1 {
        immutable_container_id: id.to_owned(),
        ownership_labels: vec![("a2a.owner".into(), "owner".into())],
    }
}

fn operator_test_authority(runtime: String, id: &str) -> OperatorContainerAuthorityV1 {
    OperatorContainerAuthorityV1 {
        runtime,
        identity: operator_test_identity(id),
    }
}

#[test]
fn operator_container_authority_refuses_cross_runtime_ambiguity() {
    let identity = operator_test_identity("immutable-id");
    assert!(select_operator_container_authority(vec![
        (
            "docker".into(),
            OperatorIdentityObservationV1::Found(identity.clone()),
        ),
        (
            "podman".into(),
            OperatorIdentityObservationV1::Found(identity.clone()),
        ),
    ],)
    .is_none());
    assert!(select_operator_container_authority(vec![
        (
            "docker".into(),
            OperatorIdentityObservationV1::Found(identity),
        ),
        ("podman".into(), OperatorIdentityObservationV1::Unknown),
    ],)
    .is_none());
}

#[test]
fn operator_container_authority_requires_full_label_identity() {
    let authority = operator_test_authority("docker".into(), "immutable-id");
    let mut changed = authority.identity.clone();
    changed
        .ownership_labels
        .push(("a2a.future".into(), "changed".into()));
    assert!(!operator_identity_matches(&authority, &changed));
    assert!(operator_identity_matches(&authority, &authority.identity));
}

#[cfg(unix)]
#[test]
fn operator_container_authority_refuses_failed_inspect() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let runtime = temp.path().join("runtime");
    let marker = temp.path().join("removed");
    std::fs::write(
            &runtime,
            format!(
                "#!/bin/sh\nif [ \"$1\" = container ] && [ \"$2\" = inspect ]; then exit 7; fi\nif [ \"$1\" = container ] && [ \"$2\" = ps ]; then printf 'immutable-id\\tstable-name\\n'; exit 0; fi\nif [ \"$1\" = rm ]; then printf called > '{}'; fi\n",
                marker.display()
            ),
        )
        .unwrap();
    let mut permissions = std::fs::metadata(&runtime).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&runtime, permissions).unwrap();
    warm_up_script(&runtime);

    let authority = operator_test_authority(runtime.to_string_lossy().into_owned(), "immutable-id");
    assert!(!operator_remove_container(&authority));
    assert!(!marker.exists());
}

#[cfg(unix)]
#[test]
fn operator_container_authority_spares_a_recycled_name() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let runtime = temp.path().join("runtime");
    let marker = temp.path().join("removed");
    std::fs::write(
            &runtime,
            format!(
                "#!/bin/sh\nif [ \"$1\" = container ] && [ \"$2\" = inspect ]; then exit 1; fi\nif [ \"$1\" = container ] && [ \"$2\" = ps ]; then printf 'new-id\\tstable-name\\n'; exit 0; fi\nif [ \"$1\" = rm ]; then printf called > '{}'; fi\n",
                marker.display()
            ),
        )
        .unwrap();
    let mut permissions = std::fs::metadata(&runtime).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&runtime, permissions).unwrap();
    warm_up_script(&runtime);

    let authority = operator_test_authority(runtime.to_string_lossy().into_owned(), "old-id");
    assert!(!operator_remove_container(&authority));
    assert!(!marker.exists());
}

#[cfg(unix)]
#[test]
fn operator_container_authority_reports_failed_exact_id_removal() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let runtime = temp.path().join("runtime");
    let marker = temp.path().join("removal-attempted");
    std::fs::write(
            &runtime,
            format!(
                "#!/bin/sh\nif [ \"$1\" = container ] && [ \"$2\" = inspect ]; then printf 'immutable-id\\t{{\"a2a.owner\":\"owner\"}}\\n'; exit 0; fi\nif [ \"$1\" = rm ]; then printf called > '{}'; exit 9; fi\nexit 1\n",
                marker.display()
            ),
        )
        .unwrap();
    let mut permissions = std::fs::metadata(&runtime).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&runtime, permissions).unwrap();
    warm_up_script(&runtime);

    let authority = operator_test_authority(runtime.to_string_lossy().into_owned(), "immutable-id");
    assert!(!operator_remove_container(&authority));
    assert!(marker.exists(), "the exact-ID removal port was not invoked");
}

#[test]
fn submit_failure_prefers_deepest_sanitized_cause_then_bounded_code() {
    let diagnostic = serde_json::json!({
        "message": "internal",
        "data": {
            "code": "provider.limit",
            "deepest_cause": "quota window exhausted"
        }
    });
    assert_eq!(
        submit_failure_message(&diagnostic),
        "quota window exhausted"
    );
    let code_only = serde_json::json!({
        "message": "internal",
        "data": { "code": "provider.limit" }
    });
    assert_eq!(submit_failure_message(&code_only), "provider.limit");
    assert_eq!(
        submit_failure_message(&serde_json::json!({ "message": "internal" })),
        "internal"
    );
}

#[test]
fn turn_log_observer_enabled_for_traces_even_without_metrics() {
    let metrics = config::MetricsConfig {
        enabled: false,
        prometheus: false,
        turn_log: false,
    };
    let traces = config::TracesConfig {
        enabled: true,
        journal_max_bytes: 16,
        journal_max_events: 16,
        artifact_max_bytes: 16,
        max_task_turns: 2,
    };

    assert!(turn_log_observer_enabled(&metrics, &traces));
}

#[test]
fn turn_log_observer_enabled_for_metrics_turn_log_without_traces() {
    let metrics = config::MetricsConfig {
        enabled: true,
        prometheus: true,
        turn_log: true,
    };
    let traces = config::TracesConfig {
        enabled: false,
        journal_max_bytes: 16,
        journal_max_events: 16,
        artifact_max_bytes: 16,
        max_task_turns: 2,
    };

    assert!(turn_log_observer_enabled(&metrics, &traces));
}

#[test]
fn turn_log_observer_disabled_when_neither_surface_needs_rows() {
    let metrics = config::MetricsConfig {
        enabled: true,
        prometheus: true,
        turn_log: false,
    };
    let traces = config::TracesConfig {
        enabled: false,
        journal_max_bytes: 16,
        journal_max_events: 16,
        artifact_max_bytes: 16,
        max_task_turns: 2,
    };

    assert!(!turn_log_observer_enabled(&metrics, &traces));
}
#[tokio::test]
async fn workflow_stats_get_pin_and_unpin_live_configured_history() {
    use bridge_core::workflow_history::{
        AttemptReservation, AttemptTerminal, ExecutionSurface, NodeCounts, WorkflowHistoryStore,
    };

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("history.sqlite");
    let primary = SqliteStore::open_shared_history(&path).unwrap();
    let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
    let reservation = AttemptReservation {
        identity: identity.clone(),
        task_id: None,
        workflow: "code-review".into(),
        task_class: "review".into(),
        surface: ExecutionSurface::Offline,
        policy: "r2f0a".into(),
        workload_fingerprint: "shape-cli".into(),
        started_ms: 1_000,
        workload_fingerprint_complete: true,
        prompt_acceptance: "not_dispatched".into(),
        pinned: false,
    };
    primary.reserve(&reservation).await.unwrap();
    primary
        .mark_prompt_acceptance(&identity.attempt_id, "dispatch_uncertain")
        .await
        .unwrap();
    let reader = SqliteStore::open_history_read_only(&path).unwrap();
    let active = reader.attempt(&identity.attempt_id).await.unwrap().unwrap();
    assert!(active.terminal.is_none());
    assert_eq!(active.reservation.prompt_acceptance, "dispatch_uncertain");
    drop(reader);
    primary
        .terminalize(
            &identity.attempt_id,
            &AttemptTerminal {
                completed_ms: 2_000,
                work_ms: 800,
                end_to_end_ms: 1_000,
                queue_ms: 0,
                cancellation_ms: 0,
                cleanup_ms: 0,
                finalization_ms: 200,
                outcome: "interrupted".into(),
                terminal_reason: "owner_recovery".into(),
                producer_terminal: "unknown".into(),
                final_message: "unknown".into(),
                process_liveness: "unknown".into(),
                terminal_evidence_capability: "unsupported".into(),
                terminal_evidence_version: "none".into(),
                terminal_evidence_source: "none".into(),
                terminal_evidence_complete: false,
                terminal_evidence_counts: Default::default(),
                degraded: true,
                prompt_acceptance: "dispatch_uncertain".into(),
                cleanup_disposition: "complete".into(),
                node_counts: NodeCounts {
                    completed: 1,
                    ..NodeCounts::default()
                },
                policy_trigger_json: None,
                phase_durations: Vec::new(),
                telemetry_complete: false,
                monotonic_clock: true,
            },
        )
        .await
        .unwrap();

    let reader = SqliteStore::open_history_read_only(&path).unwrap();
    let terminal = reader
        .attempt(&identity.attempt_id)
        .await
        .unwrap()
        .unwrap()
        .terminal
        .unwrap();
    assert_eq!(terminal.outcome, "interrupted");
    assert!(terminal.degraded);
    assert!(!terminal.telemetry_complete);
    drop(reader);

    let command = |action: &str| {
        vec![
            action.to_owned(),
            identity.attempt_id.as_str().to_owned(),
            "--store".to_owned(),
            path.to_string_lossy().into_owned(),
            "--json".to_owned(),
        ]
    };
    workflow_stats_cmd(&command("get")).await.unwrap();
    workflow_stats_cmd(&command("pin")).await.unwrap();
    workflow_stats_cmd(&command("pin")).await.unwrap();
    assert!(
        primary.completed_between(0, i64::MAX).await.unwrap()[0]
            .reservation
            .pinned
    );

    workflow_stats_cmd(&command("unpin")).await.unwrap();
    assert!(
        !primary.completed_between(0, i64::MAX).await.unwrap()[0]
            .reservation
            .pinned
    );

    let invalid = vec![
        "pin".to_owned(),
        identity.attempt_id.as_str().to_owned(),
        "--store".to_owned(),
        path.to_string_lossy().into_owned(),
        "--start-ms".to_owned(),
        "1".to_owned(),
    ];
    assert_eq!(
        parse_workflow_stats_args(&invalid)
            .err()
            .unwrap()
            .to_string(),
        "workflow-stats: incompatible_flags"
    );

    let unknown = bridge_core::ids::AttemptIdentity::initial().unwrap();
    let unknown_command = vec![
        "get".to_owned(),
        unknown.attempt_id.as_str().to_owned(),
        "--store".to_owned(),
        path.to_string_lossy().into_owned(),
        "--json".to_owned(),
    ];
    let error = workflow_stats_cmd(&unknown_command).await.unwrap_err();
    assert_eq!(error.to_string(), "workflow-stats: attempt_not_found");
}

#[tokio::test]
async fn workflow_stats_get_reports_incompatible_schema_as_typed_migration() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("incompatible-history.sqlite");
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE workflow_attempt_summaries (
                     attempt_id TEXT PRIMARY KEY
                 );",
        )
        .unwrap();
    drop(connection);

    let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
    let command = vec![
        "get".to_owned(),
        identity.attempt_id.as_str().to_owned(),
        "--store".to_owned(),
        path.to_string_lossy().into_owned(),
        "--json".to_owned(),
    ];
    let error = workflow_stats_cmd(&command).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "workflow-stats: telemetry_unavailable{reason=Migration}"
    );
}

#[test]
fn workflow_stats_rejects_config_and_store_as_typed_incompatible_flags() {
    let error = parse_workflow_stats_args(&[
        "--config".to_owned(),
        "bridge.toml".to_owned(),
        "--store".to_owned(),
        "history.sqlite".to_owned(),
    ])
    .err()
    .expect("mutually exclusive selectors must be rejected");
    assert_eq!(error.to_string(), "workflow-stats: incompatible_flags");
}

#[test]
fn workflow_stats_rejects_relative_store_as_typed_error() {
    let error =
        parse_workflow_stats_args(&["--store".to_owned(), "reader-cwd/history.sqlite".to_owned()])
            .err()
            .expect("a direct store selector must be absolute");
    assert_eq!(error.to_string(), "workflow-stats: store_path_not_absolute");
}

#[tokio::test]
async fn workflow_stats_actions_do_not_bootstrap_an_absent_platform_root() {
    if std::env::var_os("A2A_BRIDGE_TEST_STATS_NO_BOOTSTRAP").is_none() {
        let directory = tempfile::tempdir().unwrap();
        let state_root = directory.path().join("missing").join("platform-state");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("cli_tests::workflow_stats_actions_do_not_bootstrap_an_absent_platform_root")
            .arg("--exact")
            .arg("--nocapture")
            .env_remove("HOME")
            .env_remove("XDG_STATE_HOME")
            .env("A2A_BRIDGE_STATE_DIR", &state_root)
            .env("A2A_BRIDGE_TEST_STATS_NO_BOOTSTRAP", "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "workflow-stats no-bootstrap subprocess failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            !state_root.exists(),
            "workflow-stats subprocess created the absent platform root"
        );
        return;
    }

    let attempt = bridge_core::ids::AttemptIdentity::initial()
        .unwrap()
        .attempt_id
        .as_str()
        .to_owned();
    for arguments in [
        vec!["--json".to_owned()],
        vec!["get".to_owned(), attempt.clone(), "--json".to_owned()],
        vec!["pin".to_owned(), attempt.clone(), "--json".to_owned()],
        vec!["unpin".to_owned(), attempt.clone(), "--json".to_owned()],
    ] {
        let error = workflow_stats_cmd(&arguments)
            .await
            .expect_err("an absent stats allocation must refuse without bootstrap");
        assert!(
            error.to_string().contains("workflow-stats:"),
            "stats refusal lost its bounded CLI prefix: {error}"
        );
        let selected = bridge_store::sqlite::platform_history_path().unwrap();
        assert!(
            !selected.parent().unwrap().exists(),
            "stats action {arguments:?} bootstrapped the selected root"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn production_history_routes_cover_selected_and_configured_branches() {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;

    const ROUTE_TEST_NAME: &str =
        "cli_tests::production_history_routes_cover_selected_and_configured_branches";

    if let Some(case) = std::env::var_os("A2A_BRIDGE_TEST_HISTORY_ROUTE_CASE") {
        let case = case.to_string_lossy();
        let config_path =
            PathBuf::from(std::env::var_os("A2A_BRIDGE_TEST_HISTORY_ROUTE_CONFIG").unwrap());
        let input_path =
            PathBuf::from(std::env::var_os("A2A_BRIDGE_TEST_HISTORY_ROUTE_INPUT").unwrap());
        let session_cwd =
            PathBuf::from(std::env::var_os("A2A_BRIDGE_TEST_HISTORY_ROUTE_CWD").unwrap());
        if case.ends_with("configured") {
            let configured = PathBuf::from(
                std::env::var_os("A2A_BRIDGE_TEST_HISTORY_ROUTE_CONFIGURED").unwrap(),
            );
            let error = SqliteStore::open_shared_history(&configured)
                .err()
                .expect("an absent configured parent must refuse");
            assert_eq!(error.reason, R::ReadOnlyParent);
            assert_eq!(error.sqlite_primary_code, None);
            assert_eq!(error.sqlite_extended_code, None);
            assert!(!configured.parent().unwrap().exists());
        }
        let result = match case.as_ref() {
            "offline-selected" | "offline-configured" => {
                run_workflow_cmd(&[
                    "probe".into(),
                    "--input".into(),
                    input_path.to_string_lossy().into_owned(),
                    "--session-cwd".into(),
                    session_cwd.to_string_lossy().into_owned(),
                    "--config".into(),
                    config_path.to_string_lossy().into_owned(),
                ])
                .await
            }
            "smoke-selected" | "smoke-configured" => {
                crate::smoke::smoke_cmd(&[
                    "--agent".into(),
                    "api".into(),
                    "--config".into(),
                    config_path.to_string_lossy().into_owned(),
                    "--session-cwd".into(),
                    session_cwd.to_string_lossy().into_owned(),
                    "--timeout-secs".into(),
                    "5".into(),
                    "--acknowledge-billable".into(),
                    "--out".into(),
                    session_cwd
                        .join("smoke.json")
                        .to_string_lossy()
                        .into_owned(),
                ])
                .await
            }
            "mcp-selected" | "mcp-configured" => {
                std::env::remove_var(bridge_core::mcp::MANAGED_MCP_CALL_DEPTH_ENV);
                mcp_cmd(&[
                    "--config".into(),
                    config_path.to_string_lossy().into_owned(),
                ])
                .await
            }
            "serve-selected" | "serve-configured" => {
                let raw = std::fs::read_to_string(&config_path).unwrap();
                let cfg = RegistryConfig::parse(&raw).unwrap();
                open_serve_history_stores(&cfg, config_path.parent().unwrap()).map(|_| ())
            }
            other => panic!("unknown history route case {other}"),
        };
        panic!("history route witness failed to stop {case}: {result:?}");
    }

    fn wait_bounded(child: std::process::Child) -> std::process::Output {
        let pid = child.id();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let _ = tx.send(child.wait_with_output());
        });
        match rx.recv_timeout(std::time::Duration::from_secs(15)) {
            Ok(output) => output.unwrap(),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                unsafe {
                    libc::kill(pid as libc::pid_t, libc::SIGKILL);
                }
                rx.recv_timeout(std::time::Duration::from_secs(5))
                    .expect("killed route child was not reaped")
                    .expect("wait for killed route child")
            }
            Err(error) => panic!("route child waiter failed: {error}"),
        }
    }

    for (surface, expected_selected, expected_configured) in [
        (
            "offline",
            "Offline -> SelectedConcurrent\n",
            "Offline -> ConfiguredShared\n",
        ),
        (
            "smoke",
            "Smoke -> SelectedConcurrent\n",
            "Smoke -> ConfiguredShared\n",
        ),
        (
            "mcp",
            "Mcp -> SelectedLifetime\n",
            "Mcp -> ConfiguredShared\n",
        ),
        (
            "serve",
            "Serve -> SelectedLifetime\n",
            "Serve -> ConfiguredShared\n",
        ),
    ] {
        for (kind, expected) in [
            ("selected", expected_selected),
            ("configured", expected_configured),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let home = directory.path().join("home");
            let xdg_state_home = directory.path().join("xdg-state");
            let state_root = directory.path().join("platform").join("missing-state");
            let lease_root = directory.path().join("leases");
            let temp_root = directory.path().join("tmp");
            let configured_path = directory
                .path()
                .join("configured")
                .join("missing-parent")
                .join("history.sqlite");
            let config_path = directory.path().join("a2a-bridge.toml");
            let prompt_path = directory.path().join("prompt.md");
            let input_path = directory.path().join("input.md");
            let witness_path = directory.path().join("route.txt");
            let session_cwd = directory.path().join("cwd");
            std::fs::create_dir(&session_cwd).unwrap();
            std::fs::create_dir(&temp_root).unwrap();
            std::fs::write(&prompt_path, "{{input}}\nReply exactly PONG.\n").unwrap();
            std::fs::write(&input_path, "---\ntask-type: freeform\n---\nroute probe\n").unwrap();
            let store = if kind == "configured" {
                format!("\n[store]\npath = {:?}\n", configured_path)
            } else {
                String::new()
            };
            let config = format!(
                r#"default = "api"

[registry]
allowed_cmds = []

[server]
addr = "127.0.0.1:0"
{store}
[[agents]]
id = "api"
kind = "api"
base_url = "http://127.0.0.1:9/v1"
api_key_env = "A2A_BRIDGE_ROUTE_API_KEY"
model = "route-model"

[[workflows]]
id = "probe"
[[workflows.nodes]]
id = "node"
agent = "api"
prompt_file = {:?}
inputs = []
"#,
                prompt_path
            );
            std::fs::write(&config_path, config).unwrap();

            let case = format!("{surface}-{kind}");
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .arg(ROUTE_TEST_NAME)
                .arg("--exact")
                .arg("--nocapture")
                .env("HOME", &home)
                .env("XDG_STATE_HOME", &xdg_state_home)
                .env("TMPDIR", &temp_root)
                .env("A2A_BRIDGE_STATE_DIR", &state_root)
                .env("A2A_LEASE_DIR", &lease_root)
                .env("A2A_BRIDGE_ROUTE_API_KEY", "private-test-value")
                .env("A2A_BRIDGE_TEST_HISTORY_ROUTE_CASE", &case)
                .env("A2A_BRIDGE_TEST_HISTORY_ROUTE_CONFIG", &config_path)
                .env("A2A_BRIDGE_TEST_HISTORY_ROUTE_INPUT", &input_path)
                .env("A2A_BRIDGE_TEST_HISTORY_ROUTE_CWD", &session_cwd)
                .env("A2A_BRIDGE_TEST_HISTORY_ROUTE_CONFIGURED", &configured_path)
                .env("A2A_BRIDGE_TEST_HISTORY_ROUTE_WITNESS", &witness_path)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            let output = wait_bounded(command.spawn().unwrap());
            assert!(
                output.status.success(),
                "route child {case} failed:\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(std::fs::read_to_string(&witness_path).unwrap(), expected);
            assert!(!home.exists(), "{case} unexpectedly wrote below HOME");
            assert!(
                !xdg_state_home.exists(),
                "{case} unexpectedly wrote below XDG_STATE_HOME"
            );
            if surface == "mcp" {
                assert!(std::fs::read_dir(&lease_root).unwrap().next().is_some());
            }
            if kind == "selected" {
                assert!(
                    state_root.join("workflow-history.sqlite").is_file(),
                    "{case} did not really open the selected database"
                );
                assert!(!configured_path.parent().unwrap().exists());
            } else {
                assert!(!configured_path.parent().unwrap().exists());
                assert!(
                    !state_root.exists(),
                    "{case} fell back to the selected platform root"
                );
            }
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn offline_full_auto_vacuum_refuses_before_provider_effect() {
    use std::sync::atomic::{AtomicBool, Ordering};

    const TEST_NAME: &str = "cli_tests::offline_full_auto_vacuum_refuses_before_provider_effect";

    if std::env::var_os("A2A_BRIDGE_TEST_OFFLINE_FULL_VACUUM_CHILD").is_some() {
        let config =
            PathBuf::from(std::env::var_os("A2A_BRIDGE_TEST_OFFLINE_FULL_VACUUM_CONFIG").unwrap());
        let input =
            PathBuf::from(std::env::var_os("A2A_BRIDGE_TEST_OFFLINE_FULL_VACUUM_INPUT").unwrap());
        let session_cwd =
            PathBuf::from(std::env::var_os("A2A_BRIDGE_TEST_OFFLINE_FULL_VACUUM_CWD").unwrap());
        let error = run_workflow_cmd(&[
            "probe".into(),
            "--input".into(),
            input.to_string_lossy().into_owned(),
            "--session-cwd".into(),
            session_cwd.to_string_lossy().into_owned(),
            "--config".into(),
            config.to_string_lossy().into_owned(),
        ])
        .await
        .expect_err("unsupported configured history must fail closed");
        assert_eq!(
            error.to_string(),
            "run-workflow: history admission failed closed (unsupported_configuration)"
        );
        return;
    }

    fn wait_bounded(child: std::process::Child) -> std::process::Output {
        let pid = child.id();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let _ = tx.send(child.wait_with_output());
        });
        match rx.recv_timeout(std::time::Duration::from_secs(15)) {
            Ok(output) => output.unwrap(),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                unsafe {
                    libc::kill(pid as libc::pid_t, libc::SIGKILL);
                }
                rx.recv_timeout(std::time::Duration::from_secs(5))
                    .expect("killed offline child was not reaped")
                    .expect("wait for killed offline child")
            }
            Err(error) => panic!("offline child waiter failed: {error}"),
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let history_path = directory.path().join("full-auto-vacuum.sqlite");
    {
        let connection = rusqlite::Connection::open(&history_path).unwrap();
        connection
            .execute_batch(
                "PRAGMA auto_vacuum=FULL;
                     VACUUM;
                     CREATE TABLE unrelated_primary(id INTEGER PRIMARY KEY, payload BLOB);
                     INSERT INTO unrelated_primary(payload) VALUES(zeroblob(8192));",
            )
            .unwrap();
        assert_eq!(
            connection
                .query_row("PRAGMA auto_vacuum", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            1,
        );
    }
    let before = std::fs::read(&history_path).unwrap();

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let provider_addr = listener.local_addr().unwrap();
    let provider_seen = std::sync::Arc::new(AtomicBool::new(false));
    let provider_stop = std::sync::Arc::new(AtomicBool::new(false));
    let thread_seen = std::sync::Arc::clone(&provider_seen);
    let thread_stop = std::sync::Arc::clone(&provider_stop);
    let provider = std::thread::spawn(move || {
        use std::io::{Read as _, Write as _};

        while !thread_stop.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    thread_seen.store(true, Ordering::SeqCst);
                    stream
                        .set_read_timeout(Some(std::time::Duration::from_secs(1)))
                        .unwrap();
                    let mut request = [0_u8; 1024];
                    let _ = stream.read(&mut request);
                    let _ = stream.write_all(
                            b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(error) => panic!("fake provider listener failed: {error}"),
            }
        }
    });

    let config_path = directory.path().join("a2a-bridge.toml");
    let prompt_path = directory.path().join("prompt.md");
    let input_path = directory.path().join("input.md");
    let session_cwd = directory.path().join("cwd");
    let home = directory.path().join("home");
    let state_root = directory.path().join("state");
    let lease_root = directory.path().join("leases");
    let temp_root = directory.path().join("tmp");
    std::fs::create_dir(&session_cwd).unwrap();
    std::fs::create_dir(&temp_root).unwrap();
    std::fs::write(&prompt_path, "{{input}}\nReply exactly PONG.\n").unwrap();
    std::fs::write(
        &input_path,
        "---\ntask-type: freeform\n---\noffline probe\n",
    )
    .unwrap();
    std::fs::write(
        &config_path,
        format!(
            r#"default = "api"

[registry]
allowed_cmds = []

[server]
addr = "127.0.0.1:0"

[store]
path = {:?}

[[agents]]
id = "api"
kind = "api"
base_url = "http://{provider_addr}/v1"
api_key_env = "A2A_BRIDGE_TEST_OFFLINE_FULL_VACUUM_API_KEY"
model = "test-model"

[[workflows]]
id = "probe"
[[workflows.nodes]]
id = "node"
agent = "api"
prompt_file = {:?}
inputs = []
"#,
            history_path, prompt_path
        ),
    )
    .unwrap();

    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .arg(TEST_NAME)
        .arg("--exact")
        .arg("--nocapture")
        .env("HOME", &home)
        .env("TMPDIR", &temp_root)
        .env("A2A_BRIDGE_STATE_DIR", &state_root)
        .env("A2A_LEASE_DIR", &lease_root)
        .env(
            "A2A_BRIDGE_TEST_OFFLINE_FULL_VACUUM_API_KEY",
            "private-test-value",
        )
        .env("A2A_BRIDGE_TEST_OFFLINE_FULL_VACUUM_CHILD", "1")
        .env("A2A_BRIDGE_TEST_OFFLINE_FULL_VACUUM_CONFIG", &config_path)
        .env("A2A_BRIDGE_TEST_OFFLINE_FULL_VACUUM_INPUT", &input_path)
        .env("A2A_BRIDGE_TEST_OFFLINE_FULL_VACUUM_CWD", &session_cwd)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let output = wait_bounded(command.spawn().unwrap());
    provider_stop.store(true, Ordering::SeqCst);
    provider.join().unwrap();

    assert_eq!(
        std::fs::read(&history_path).unwrap(),
        before,
        "offline refusal changed configured database bytes"
    );
    assert!(
        !provider_seen.load(Ordering::SeqCst),
        "unsupported history reached the provider endpoint"
    );
    assert!(
        output.status.success(),
        "offline refusal child failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(unix)]
#[test]
fn workflow_stats_resolves_relative_store_from_canonical_config_owner() {
    use std::os::unix::fs::symlink;

    let directory = tempfile::tempdir().unwrap();
    let owner = directory.path().join("owner");
    let alias = directory.path().join("alias");
    std::fs::create_dir_all(&owner).unwrap();
    std::fs::create_dir_all(&alias).unwrap();
    let config = owner.join("bridge.toml");
    std::fs::write(
        &config,
        "default = \"api\"\n\
             [[agents]]\n\
             id = \"api\"\n\
             kind = \"api\"\n\
             [server]\n\
             [store]\n\
             path = \"ledger/history.sqlite\"\n",
    )
    .unwrap();
    let linked_config = alias.join("bridge.toml");
    symlink(&config, &linked_config).unwrap();
    let canonical_owner = config.canonicalize().unwrap().parent().unwrap().to_owned();
    let parsed = parse_workflow_stats_args(&[
        "--config".to_owned(),
        linked_config.to_string_lossy().into_owned(),
    ])
    .unwrap();

    assert_eq!(
        workflow_stats_path(&parsed).unwrap(),
        (
            canonical_owner.join("ledger/history.sqlite"),
            Some(bridge_store::sqlite::HistoryAllocationKind::Configured),
        )
    );
}

/// B2 (T-B1): `run_blocking` must run its closure OFF the runtime worker. On a current-thread
/// runtime (the `#[tokio::test]` default), a ticker on the single worker can only advance while
/// the blocking closure sleeps IF that closure is on the blocking pool; if it ran inline it would
/// stall the worker and the ticker couldn't tick. Direct proof the offload removes the block.
#[tokio::test]
async fn run_blocking_offloads_off_the_runtime_worker() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    let ticks = Arc::new(AtomicUsize::new(0));
    let ticks_c = Arc::clone(&ticks);
    let ticker = tokio::spawn(async move {
        for _ in 0..40 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            ticks_c.fetch_add(1, Ordering::SeqCst);
        }
    });
    // Block a thread for ~100ms; the current-thread worker is free to run the ticker only if this
    // is on the blocking pool.
    run_blocking(|| std::thread::sleep(std::time::Duration::from_millis(100))).await;
    let during = ticks.load(Ordering::SeqCst);
    assert!(
            during >= 3,
            "ticker must advance while run_blocking's closure sleeps on the blocking pool; got {during}"
        );
    ticker.abort();
}

#[tokio::test]
async fn drain_turn_outcomes() {
    use bridge_core::ports::{BackendStream, Update};
    let done = |sr: &str| {
        Ok(Update::Done {
            stop_reason: sr.into(),
            prefix_attestation: Default::default(),
        })
    };
    // end_turn → complete
    let s: BackendStream = Box::pin(tokio_stream::iter(vec![done("end_turn")]));
    assert_eq!(
        turn::drain_turn(s).await,
        turn::TurnOutcome {
            completed: true,
            last_err: None,
        }
    );
    // cancelled → incomplete
    let s: BackendStream = Box::pin(tokio_stream::iter(vec![done("cancelled")]));
    assert_eq!(
        turn::drain_turn(s).await,
        turn::TurnOutcome {
            completed: false,
            last_err: None,
        }
    );
    // clean end without Done → incomplete (the executor-divergence guard)
    let s: BackendStream = Box::pin(tokio_stream::iter(Vec::<
        Result<Update, bridge_core::error::BridgeError>,
    >::new()));
    assert_eq!(
        turn::drain_turn(s).await,
        turn::TurnOutcome {
            completed: false,
            last_err: None,
        }
    );
    // stream error → incomplete, with the last pre-completion error preserved
    let crashed = bridge_core::error::BridgeError::agent_crashed("x");
    let s: BackendStream = Box::pin(tokio_stream::iter(vec![Err(crashed.clone())]));
    assert_eq!(
        turn::drain_turn(s).await,
        turn::TurnOutcome {
            completed: false,
            last_err: Some(crashed),
        }
    );
    // multiple pre-completion errors → the last one wins
    let first = bridge_core::error::BridgeError::agent_crashed("first");
    let last = bridge_core::error::BridgeError::AgentOverloaded;
    let s: BackendStream = Box::pin(tokio_stream::iter(vec![
        Err(first),
        Err(last.clone()),
        done("cancelled"),
    ]));
    assert_eq!(
        turn::drain_turn(s).await,
        turn::TurnOutcome {
            completed: false,
            last_err: Some(last),
        }
    );
    // Done then a trailing teardown Err → STILL complete (completion latches)
    let s: BackendStream = Box::pin(tokio_stream::iter(vec![
        done("end_turn"),
        Err(bridge_core::error::BridgeError::agent_crashed("teardown")),
    ]));
    assert_eq!(
        turn::drain_turn(s).await,
        turn::TurnOutcome {
            completed: true,
            last_err: None,
        }
    );
    // Pre-completion error remains observable even if the turn later completes.
    let pre_done = bridge_core::error::BridgeError::agent_crashed("before-done");
    let s: BackendStream = Box::pin(tokio_stream::iter(vec![
        Err(pre_done.clone()),
        done("end_turn"),
        Err(bridge_core::error::BridgeError::agent_crashed("teardown")),
    ]));
    assert_eq!(
        turn::drain_turn(s).await,
        turn::TurnOutcome {
            completed: true,
            last_err: Some(pre_done),
        }
    );
}

#[test]
fn make_policy_selects_defer_and_timeout_default() {
    let cfg = RegistryConfig::parse(
            "default=\"k\"\n[[agents]]\nid=\"k\"\ncmd=\"k\"\n[server]\npermission_policy=\"defer\"\npermission_timeout_ms=5000\n",
        )
        .unwrap();
    assert!(matches!(
        make_policy(&cfg.server).interactive_decide(
            &bridge_core::domain::PermissionRequest::interactive(),
            &bridge_core::domain::SessionContext::test(),
        ),
        bridge_core::ports::PolicyOutcome::Defer
    ));
    assert_eq!(permission_timeout_ms(&cfg.server), 5000);

    let cfg = RegistryConfig::parse("default=\"k\"\n[[agents]]\nid=\"k\"\ncmd=\"k\"\n[server]\n")
        .unwrap();
    assert!(matches!(
        make_policy(&cfg.server).interactive_decide(
            &bridge_core::domain::PermissionRequest::read(),
            &bridge_core::domain::SessionContext::test(),
        ),
        bridge_core::ports::PolicyOutcome::Decide(Ok(
            bridge_core::domain::PermissionDecision::Approve
        ))
    ));
    assert_eq!(permission_timeout_ms(&cfg.server), 120_000);
}

#[test]
fn session_inject_parser_builds_append_payload() {
    let path = std::env::temp_dir().join(format!("a2a-bridge-inject-{}.txt", std::process::id()));
    std::fs::write(&path, "queued text").unwrap();
    let args = vec![
        "inject".to_string(),
        "ctx-cli".to_string(),
        "--input".to_string(),
        path.to_string_lossy().to_string(),
        "--append".to_string(),
        "--dedupe".to_string(),
        "k1".to_string(),
    ];

    let (method, params) = build_session_rpc(&args).unwrap();

    let _ = std::fs::remove_file(&path);
    assert_eq!(method, "SessionInject");
    assert_eq!(params["contextId"], "ctx-cli");
    assert_eq!(params["text"], "queued text");
    assert_eq!(params["mode"], "append_next_turn");
    assert_eq!(params["dedupeKey"], "k1");
}

#[test]
fn session_permit_parser_builds_approve_payload() {
    let args = vec![
        "permit".to_string(),
        "req-cli".to_string(),
        "--context".to_string(),
        "ctx-cli".to_string(),
        "--generation".to_string(),
        "4".to_string(),
        "--op".to_string(),
        "turn-4".to_string(),
        "--approve".to_string(),
        "--option".to_string(),
        "approved".to_string(),
    ];

    let (method, params) = build_session_rpc(&args).unwrap();

    assert_eq!(method, "SessionPermit");
    assert_eq!(params["contextId"], "ctx-cli");
    assert_eq!(params["generation"], 4);
    assert_eq!(params["op"], "turn-4");
    assert_eq!(params["requestId"], "req-cli");
    assert_eq!(
        params["decision"],
        serde_json::json!({ "decision": "approve", "optionId": "approved" })
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn production_capture_failures_settle_custody_and_publish_abort() {
    for mode in ["terminal_error", "usage_write_fail"] {
        let f = implement_accounting_support::Fixture::new(3);
        std::fs::write(f.dir.path().join("mode"), mode).unwrap();
        let result = implement_cmd(&[
            "--input".into(),
            f.dir.path().join("task.md").to_str().unwrap().into(),
            "--repo".into(),
            f.dir.path().join("source").to_str().unwrap().into(),
            "--config".into(),
            f.config.to_str().unwrap().into(),
            "--lang".into(),
            "none".into(),
        ])
        .await;
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("workflow did not complete"));
        let ck = implement_resume::load_checkpoint(&f.clone_path()).unwrap();
        assert_eq!(ck.phase, implement_resume::ImplementPhase::Abort);
        let custody = implement_resume::load_custody(&f.clone_path()).unwrap();
        assert!(
            custody
                .as_ref()
                .and_then(|c| c.last_error.as_deref())
                .is_none(),
            "{custody:?}"
        );
        assert_eq!(f.prompts().len(), usize::from(mode == "usage_write_fail"));
        let rows = f.rows();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].dispatched && !rows[0].finalized);
        let archive = f
            .dir
            .path()
            .join("evidence")
            .join(bridge_controller::evidence::repo_key(&ck.source_repo).unwrap())
            .join(format!("{}.tar.gz", ck.task_id));
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(
            std::fs::File::open(archive).unwrap(),
        ));
        let entry = archive
            .entries()
            .unwrap()
            .map(|entry| entry.unwrap())
            .find(|entry| entry.path().unwrap().as_ref() == Path::new("manifest.json"))
            .unwrap();
        let manifest: bridge_controller::evidence::Manifest =
            serde_json::from_reader(entry).unwrap();
        assert_eq!(manifest.terminal_phase, "abort");
        assert_eq!(manifest.task_id, ck.task_id);
        assert!(manifest.included.iter().any(|item| item.kind == "spec"));
    }
}

#[tokio::test]
async fn implement_review_drain_preserves_composite_failures() {
    use bridge_workflow::executor::{WorkflowEvent, WorkflowOutcome};
    let telemetry = ImplementAttemptTelemetry::new("review-failure");
    let mut failure =
        bridge_core::translator::AccountingFailureV1::from(BridgeError::ModelNotAvailable);
    failure.persistence = Some(BridgeError::StoreFailure);
    let stream = Box::pin(futures::stream::iter([
        Err(failure.clone()),
        Ok(WorkflowEvent::Terminal {
            outcome: WorkflowOutcome::Completed,
            output: "payload".into(),
        }),
    ]));
    let (completed, output, _) = drain_review(stream, telemetry.as_ref()).await;
    assert!(!completed);
    assert_eq!(output, "payload");
    assert_eq!(
        *telemetry.accounting_failures.lock().unwrap(),
        vec![failure]
    );
}

struct AccountingImplementBackend {
    mode: u8,
    prompts: std::sync::atomic::AtomicUsize,
}
#[async_trait::async_trait]
impl bridge_core::ports::AgentBackend for AccountingImplementBackend {
    async fn prompt(
        &self,
        _: &bridge_core::ids::SessionId,
        _: Vec<bridge_core::domain::Part>,
    ) -> Result<bridge_core::ports::BackendStream, BridgeError> {
        self.prompts
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        match self.mode {
            0 => Err(BridgeError::AgentOverloaded),
            1 => Err(BridgeError::ModelNotAvailable),
            _ => Ok(Box::pin(futures::stream::iter([Ok(
                bridge_core::ports::Update::done("end_turn"),
            )]))),
        }
    }
    async fn cancel(&self, _: &bridge_core::ids::SessionId) -> Result<(), BridgeError> {
        Ok(())
    }
    async fn retire(&self) -> Result<(), BridgeError> {
        Ok(())
    }
    fn resource_flight_v1(
        &self,
    ) -> Result<bridge_core::ports::BackendResourceFlightV1, BridgeError> {
        Ok(bridge_core::ports::BackendResourceFlightV1::LegacyV2)
    }
    async fn set_host_custody(&self, _: bool) -> Result<(), BridgeError> {
        if self.mode == 2 {
            Err(BridgeError::PermissionDenied)
        } else {
            Ok(())
        }
    }
}
#[async_trait::async_trait]
impl resilient::WarmRebuild for AccountingImplementBackend {
    async fn rebuild(&self) -> Result<Arc<dyn bridge_core::ports::AgentBackend>, BridgeError> {
        Ok(Arc::new(Self {
            mode: 3,
            prompts: Default::default(),
        }))
    }
}

#[tokio::test]
async fn production_implement_accounting_keeps_typed_failures_and_rebuild_roles() {
    for mode in 0..4 {
        let (root, source, clone, config) = custody_fixture();
        let provider = implement_accounting_support::Fixture::new(3);
        let cfg = RegistryConfig::parse(&format!(
                "default='writer'\nallowed_cwd_root={0:?}\n[store]\npath='usage.sqlite'\n[[agents]]\nid='writer'\nkind='container_rw'\ncmd='fixture'\nmodel='good'\neffort='high'\nmode='write'\n[agents.sandbox]\nruntime={1:?}\nimage='fixture'\nmount={0:?}\naccess='rw'\negress='open'\n[[workflows]]\nid='edit'\n[[workflows.nodes]]\nid='edit'\nagent='writer'\nprompt_text='EDIT'\ninputs=[]\n[server]\n", root.path().to_str().unwrap(), provider.dir.path().join("runtime").to_str().unwrap()
            )).unwrap();
        let graph = cfg
            .load_workflows(root.path())
            .unwrap()
            .into_values()
            .next()
            .unwrap();
        let telemetry = ImplementAttemptTelemetry::admit(
            "fixture",
            cfg.billing_provider_v1().unwrap(),
            cfg.store.as_ref().map(|store| store.path.as_str()),
            root.path(),
            &clone,
        )
        .unwrap();
        let snapshot = cfg.into_snapshot().unwrap();
        let run = bridge_core::run_identity::RunHandle {
            instance_id: "fixture".into(),
            host: "fixture".into(),
            lease: "/unused".into(),
            start: "0".into(),
        };
        let cwd = bridge_core::SessionCwd::parse(clone.to_str().unwrap()).unwrap();
        let warm = build_warm_impl(
            &graph,
            None,
            &snapshot,
            &config,
            &run,
            Arc::new(AutoPolicy),
            &cwd,
            "fixture",
            None,
            None,
            None,
            &source,
            telemetry.as_ref(),
            "implement_edit",
        )
        .await
        .unwrap();
        warm.warm.retire().await.unwrap();
        if mode == 3 {
            std::fs::write(provider.dir.path().join("mode"), "replacement_reject").unwrap();
        }
        let backend = Arc::new(AccountingImplementBackend {
            mode: if mode == 3 { 0 } else { mode },
            prompts: Default::default(),
        });
        let runner = resilient::ResilientWarm::new(
            backend.clone(),
            warm.rebuild.clone(),
            warm.session_spec,
            1,
            Arc::new(|| Ok(())),
        );
        assert_eq!(
            run_direct_implement_turn(
                &runner,
                &warm.impl_session,
                vec![bridge_core::domain::Part {
                    text: "EDIT".into()
                }],
                telemetry.as_ref()
            )
            .await,
            mode == 0
        );
        let failures = telemetry.accounting_failures.lock().unwrap().clone();
        assert_eq!(
            failures[0].original,
            match mode {
                0 | 3 => BridgeError::AgentOverloaded,
                1 => BridgeError::ModelNotAvailable,
                _ => BridgeError::PermissionDenied,
            }
        );
        assert!(failures[0].persistence.is_none());
        if mode == 3 {
            assert_eq!(failures.len(), 2);
            let BridgeError::AgentFailure { diagnostic } = &failures[1].original else {
                panic!("replacement setup lost its typed failure");
            };
            assert_eq!(
                diagnostic.failed_phase(),
                bridge_core::diagnostics::DiagnosticPhase::ConfigApply
            );
            assert!(!diagnostic.prompt_may_have_been_accepted());
            assert!(failures[1].persistence.is_none());
        }
        assert_eq!(
            backend.prompts.load(std::sync::atomic::Ordering::SeqCst),
            usize::from(mode != 2)
        );
        runner.retire().await.unwrap();
        let store =
            rusqlite::Connection::open(root.path().join("usage.sqlite.usage-v1.sqlite")).unwrap();
        let rows: Vec<bridge_core::accounting::UsageAttemptV1> = store
            .prepare("SELECT record_json FROM usage_attempts_v1 ORDER BY rowid")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .map(|row| serde_json::from_str(&row.unwrap()).unwrap())
            .collect();
        assert_eq!(rows.len(), if mode == 0 || mode == 3 { 2 } else { 1 });
        assert_eq!(rows[0].dispatched, mode != 2);
        assert_eq!(rows[0].finalized, mode == 2);
        if mode == 0 || mode == 3 {
            assert_eq!(provider.setups().len(), 1);
            assert_ne!(rows[0].id, rows[1].id);
            assert_eq!(rows[1].attribution.attempt_kind, "implement_edit_rebuild");
            assert!(rows[1].dispatched);
            assert_eq!(rows[1].finalized, mode == 0);
        }
    }
}

struct FakeTurnRunner {
    completed: bool,
    seen: std::sync::Mutex<Vec<(String, Vec<String>)>>,
}

#[async_trait::async_trait]
impl turn::TurnRunner for FakeTurnRunner {
    async fn run_turn(
        &self,
        session: &bridge_core::ids::SessionId,
        parts: Vec<bridge_core::domain::Part>,
    ) -> bool {
        self.seen.lock().unwrap().push((
            session.as_str().to_string(),
            parts.into_iter().map(|p| p.text).collect(),
        ));
        self.completed
    }
}

#[tokio::test]
async fn turn_runner_fake() {
    let runner = FakeTurnRunner {
        completed: true,
        seen: std::sync::Mutex::new(Vec::new()),
    };
    let session = bridge_core::ids::SessionId::parse("implement-test").unwrap();

    assert!(
        runner
            .run_turn(
                &session,
                vec![bridge_core::domain::Part {
                    text: "hello".into()
                }]
            )
            .await
    );
    assert_eq!(
        runner.seen.lock().unwrap().as_slice(),
        &[("implement-test".to_string(), vec!["hello".to_string()])]
    );
}

struct ObservedOnlyTurnRunner {
    completed: bool,
    observed: std::sync::atomic::AtomicUsize,
    seen: std::sync::Mutex<Vec<(String, Vec<String>)>>,
}

#[async_trait::async_trait]
impl turn::TurnRunner for ObservedOnlyTurnRunner {
    async fn run_turn(
        &self,
        _session: &bridge_core::ids::SessionId,
        _parts: Vec<bridge_core::domain::Part>,
    ) -> bool {
        panic!("production implement turns must use run_turn_observed")
    }

    async fn run_turn_observed(
        &self,
        session: &bridge_core::ids::SessionId,
        parts: Vec<bridge_core::domain::Part>,
        _observer: Arc<dyn bridge_core::ports::DiagnosticObserver>,
    ) -> bool {
        self.observed
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.seen.lock().unwrap().push((
            session.as_str().to_string(),
            parts.into_iter().map(|part| part.text).collect(),
        ));
        self.completed
    }
}

#[tokio::test]
async fn direct_implement_turn_uses_observed_runner_and_preserves_result() {
    let session = bridge_core::ids::SessionId::parse("implement-observed").unwrap();

    for completed in [true, false] {
        let telemetry = ImplementAttemptTelemetry::new("implement-observed-attempt");
        let runner = ObservedOnlyTurnRunner {
            completed,
            observed: std::sync::atomic::AtomicUsize::new(0),
            seen: std::sync::Mutex::new(Vec::new()),
        };
        let result = run_direct_implement_turn(
            &runner,
            &session,
            vec![bridge_core::domain::Part {
                text: "implement payload".into(),
            }],
            telemetry.as_ref(),
        )
        .await;

        assert_eq!(result, completed);
        assert_eq!(runner.observed.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(
            runner.seen.lock().unwrap().as_slice(),
            &[(
                "implement-observed".to_string(),
                vec!["implement payload".to_string()]
            )]
        );
        let counts = telemetry.evidence().counts();
        assert_eq!(counts.reached, 1);
        assert_eq!(counts.valid, 0);
        assert_eq!(counts.missing, 0);
        assert_eq!(counts.invalid, 0);
    }
}

fn custody_git(repo: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().into()
}

fn custody_fixture() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    let clone = root.path().join(".a2a-implement/impl-test");
    let remote = root.path().join("backup.git");
    std::fs::create_dir(&source).unwrap();
    std::fs::create_dir_all(clone.parent().unwrap()).unwrap();
    custody_git(&source, &["init", "-q", "-b", "main"]);
    custody_git(&source, &["config", "user.name", "Operator"]);
    custody_git(
        &source,
        &["config", "user.email", "operator@example.invalid"],
    );
    custody_git(&source, &["commit", "--allow-empty", "-qm", "base"]);
    let base = custody_git(&source, &["rev-parse", "HEAD"]);
    custody_git(&source, &["branch", "release"]);
    custody_git(&source, &["init", "--bare", remote.to_str().unwrap()]);
    custody_git(&source, &["remote", "add", "origin", "../backup.git"]);
    custody_git(
        &source,
        &[
            "clone",
            "-q",
            source.to_str().unwrap(),
            clone.to_str().unwrap(),
        ],
    );
    custody_git(&clone, &["switch", "-qc", "implement/impl-test"]);
    std::fs::write(clone.join("work"), "work\n").unwrap();
    custody_git(&clone, &["add", "work"]);
    custody_git(
        &clone,
        &[
            "-c",
            "user.name=bot",
            "-c",
            "user.email=bot@example.invalid",
            "commit",
            "-qm",
            "work",
        ],
    );
    let sha = custody_git(&clone, &["rev-parse", "HEAD"]);
    // Deliberately write the old checkpoint shape (no custody field).
    let value = serde_json::json!({
        "schema_version":1,"resume_id":"impl-test","task_id":"impl-test","task_brief":"test",
        "source_repo":source,"clone_path":clone,"config_path":"/cfg","branch":"implement/impl-test",
        "base_ref":"release","base_commit":base,"current_commit":sha,"original_message":"work",
        "edit_workflow":"e","fix_workflow":"f","loop_max_attempts":3,"attempt_next":1,
        "phase":"FirstCommitCreated","created_at_ms":0,"updated_at_ms":0
    });
    let path = implement_resume::checkpoint_path(&clone);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
    (root, source, clone, remote)
}

#[cfg(unix)]
#[tokio::test]
async fn runtime_freeze_blocks_config_replacement_after_admission_until_git_finishes() {
    use std::os::unix::fs::PermissionsExt;
    struct Writer(std::process::Child);
    impl Drop for Writer {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    async fn exists(path: &Path) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !path.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }
    for restore in [false, true] {
        let (_root, _source, clone, _) = custody_fixture();
        let ready = clone.with_file_name("ready");
        let request = clone.with_file_name("replace-request");
        let replaced = clone.with_file_name("replaced");
        let finished = clone.with_file_name("writer-finished");
        let marker = clone.with_file_name("host-smudge-marker");
        let payload = clone.with_file_name("payload");
        let config = clone.join(".git/config");
        let mut malicious = std::fs::read_to_string(&config).unwrap();
        malicious.push_str(&format!(
            "\n[filter \"x\"]\nsmudge = \"cat; echo executed >> '{}'\"\n",
            marker.display()
        ));
        std::fs::write(&payload, malicious).unwrap();
        std::fs::write(clone.join(".git/info/attributes"), "* filter=x\n").unwrap();
        std::fs::write(clone.join("work"), "dirty\n").unwrap();
        let runtime = clone.parent().unwrap().join("test-runtime");
        std::fs::write(
            &runtime,
            r#"#!/bin/sh
case "$1" in
inspect)
  id="$4"
  kill -0 "$id" || exit 1
  paused=false
  if [ -r "/proc/$id/status" ]; then
    while read label value rest; do
      if [ "$label" = State: ] && [ "$value" = T ]; then paused=true; fi
    done < "/proc/$id/status"
  else
    state=$(ps -o stat= -p "$id")
    case "$state" in *T*) paused=true;; esac
  fi
  printf '%s true %s\n' "$id" "$paused"
  ;;
pause|unpause)
  if [ "$1" = pause ]; then signal=STOP; expected=T; else signal=CONT; expected=S; fi
  kill -"$signal" "$2" || exit 1
  # Signals are asynchronous. Confirm the fake runtime's own transition before returning.
  # Linux test images need no external `ps` utility.
  remaining=500
  while [ "$remaining" -gt 0 ]; do
    paused=false
    if [ -r "/proc/$2/status" ]; then
      while read label value rest; do
        if [ "$label" = State: ] && [ "$value" = T ]; then paused=true; fi
      done < "/proc/$2/status"
    else
      state=$(ps -o stat= -p "$2") || exit 1
      case "$state" in *T*) paused=true;; esac
    fi
    case "$expected:$paused" in T:true|S:false) exit 0;; esac
    remaining=$((remaining - 1))
    sleep 0.01
  done
  exit 1
  ;;
*) exit 1 ;;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
        warm_up_script(&runtime);
        let mut writer = Writer(
            std::process::Command::new("python3")
                .arg("-c")
                .arg(
                    r#"
import pathlib, sys, time
ready, request, payload, config, replaced, finished = map(pathlib.Path, sys.argv[1:])
ready.touch()
while not request.exists(): time.sleep(0.001)
config.write_bytes(payload.read_bytes())
replaced.touch()
# Remain live until the runtime has confirmed unpause and the host has observed replacement.
while not finished.exists(): time.sleep(0.001)
"#,
                )
                .args([&ready, &request, &payload, &config, &replaced, &finished])
                .spawn()
                .unwrap(),
        );
        exists(&ready).await;
        let id = writer.0.id().to_string();
        bridge_container::set_container_host_custody(runtime.to_str().unwrap(), &id, true)
            .await
            .unwrap();
        implement::guard_clone(&clone).unwrap();
        // Synchronized attack: request replacement only AFTER admission. The actual process is
        // stopped, so it cannot replace config until custody is released after Git completion.
        std::fs::write(&request, "replace now").unwrap();
        if restore {
            implement::restore_branch(&clone, "implement/impl-test", "HEAD").unwrap();
        } else {
            implement::reset_worktree_to_head(&clone).unwrap();
        }
        assert!(!replaced.exists());
        assert!(!marker.exists());
        bridge_container::set_container_host_custody(runtime.to_str().unwrap(), &id, false)
            .await
            .unwrap();
        exists(&replaced).await;
        assert!(implement::guard_clone(&clone).is_err());
        assert!(!marker.exists());
        std::fs::write(&finished, "").unwrap();
        assert!(writer.0.wait().unwrap().success());
    }
}

#[test]
fn local_review_designation_is_explicit_and_defaults_to_false() {
    for id in [
        "audit",
        "preview",
        "code-review",
        "spec-review-oc",
        "implement-review-light",
    ] {
        for flag in ["", "review = false", "review = true"] {
            let workflow: config::WorkflowToml =
                toml::from_str(&format!("id = {id:?}\n{flag}")).unwrap();
            assert_eq!(workflow.review, flag == "review = true");
        }
    }
}

// Inspect every shipped workflow's review prompts, rather than relying on a naming convention.
fn shipped_review_workflows() -> std::collections::BTreeSet<String> {
    let examples = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples");
    let mut ids = std::collections::BTreeSet::new();
    for entry in std::fs::read_dir(examples).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|ext| ext != "toml") {
            continue;
        }
        let raw = std::fs::read_to_string(&path).unwrap();
        let cfg = config::RegistryConfig::parse(&raw).unwrap();
        for workflow in cfg.workflows {
            let has_review_prompt = workflow.nodes.iter().any(|node| {
                node.prompt.as_deref().is_some_and(|p| p.contains("review"))
                    || node
                        .prompt_file
                        .as_deref()
                        .is_some_and(|p| p.contains("review"))
            });
            if has_review_prompt {
                assert!(
                    workflow.review,
                    "{}: {} lacks review = true",
                    path.display(),
                    workflow.id
                );
                ids.insert(workflow.id);
            }
        }
    }
    for id in [
        "code-review",
        "spec-review",
        "plan-review",
        "spec-review-oc",
        "plan-review-oc",
    ] {
        assert!(ids.contains(id), "missing shipped review workflow {id}");
    }
    ids
}

#[test]
fn every_shipped_review_workflow_is_explicitly_designated() {
    shipped_review_workflows();
    let initialized = build_init_config(&["codex".into(), "claude".into()], None).unwrap();
    let cfg = config::RegistryConfig::parse(&initialized).unwrap();
    for workflow in cfg.workflows {
        assert_eq!(workflow.review, workflow.id != "design", "{}", workflow.id);
    }
}

#[tokio::test]
async fn review_history_workflow_without_checkpoint_or_out_archives_exact_revision() {
    if let Ok(raw) = std::env::var("A2A_TEST_REVIEW_ARGS") {
        let args: Vec<String> = serde_json::from_str(&raw).unwrap();
        Box::pin(run_workflow_cmd(&args)).await.unwrap();
        return;
    }
    let (root, source, clone, remote) = custody_fixture();
    std::fs::remove_file(implement_resume::checkpoint_path(&clone)).unwrap();
    custody_git(&clone, &["config", "user.name", "Fixture"]);
    custody_git(&clone, &["config", "user.email", "fixture@example.invalid"]);
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("work", clone.join("internal-link")).unwrap();
        custody_git(&clone, &["add", "internal-link"]);
        custody_git(
            &clone,
            &["commit", "-qm", "internal symlink review fixture"],
        );
    }

    let adapter = root.path().join("reviewer.py");
    std::fs::write(&adapter, r#"
import json, sys, pathlib, subprocess
source = pathlib.Path(sys.argv[1])
mode = sys.argv[2]
for line in sys.stdin:
    req = json.loads(line)
    if 'id' not in req: continue
    method = req.get('method')
    result = {}
    if method == 'initialize': result = {'protocolVersion':1, 'agentCapabilities':{}, 'authMethods':[]}
    if method == 'session/new':
        reviewed = pathlib.Path(req['params']['cwd'])
        result = {'sessionId':'review'}
    if method == 'session/prompt':
        with open(pathlib.Path(__file__).with_name('prompts.log'), 'a') as log: log.write('prompt\n')
        if mode == 'review':
            # The immutable ref and incomplete reservation must exist before prompt dispatch.
            records = json.loads((source / '.git/a2a-bridge/review-history.json').read_text())
            record = records[-1]
            remote = pathlib.Path(sys.argv[3])
            published = subprocess.check_output(['git', '-C', str(remote), 'rev-parse', record['reference']], text=True).strip()
            assert published == record['reviewed_sha'] and record['status'] == 'incomplete'
            link = reviewed / 'internal-link'
            assert link.is_symlink() and link.readlink() == pathlib.Path('work')
            assert link.read_text() == (reviewed / 'work').read_text()
            # Synchronized edit/read/restore: an original-checkout reader would see the wrong bytes.
            original = (source / 'work').read_text()
            (source / 'work').write_text('transient editor change')
            observed = (reviewed / 'work').read_text()
            (source / 'work').write_text(original)
            assert reviewed != source and observed == original
        print(json.dumps({'jsonrpc':'2.0','method':'session/update','params':{'sessionId':'review','update':{'sessionUpdate':'agent_message_chunk','content':{'type':'text','text':'VERDICT: APPROVE\nSUMMARY: standalone review'}}}}), flush=True)
        result = {'stopReason':'end_turn'}
    print(json.dumps({'jsonrpc':'2.0','id':req['id'],'result':result}), flush=True)
"#).unwrap();
    let launch_clone = root.path().join("launch-clone");
    custody_git(
        &source,
        &[
            "clone",
            "-q",
            source.to_str().unwrap(),
            launch_clone.to_str().unwrap(),
        ],
    );
    assert_ne!(
        custody_git(&launch_clone, &["rev-parse", "HEAD"]),
        custody_git(&clone, &["rev-parse", "HEAD"])
    );
    let config = root.path().join("workflow.toml");
    std::fs::write(root.path().join("prompt.md"), "Review {{input}}").unwrap();
    let evidence = root.path().join("evidence");
    std::fs::write(
        &config,
        format!(
            r#"default = "reviewer"
[[agents]]
id = "reviewer"
cmd = "python3"
args = ["{}", "{}", "review", "{}"]
session_cwd = "{}"
[[workflows]]
id = "code-review"
review = true
[[workflows.nodes]]
id = "review"
agent = "reviewer"
prompt_file = "prompt.md"
inputs = []
[store]
path = "{}"
[evidence]
path = "{}"
[server]
"#,
            adapter.display(),
            clone.display(),
            remote.display(),
            clone.display(),
            root.path().join("history.sqlite").display(),
            evidence.display()
        ),
    )
    .unwrap();
    let brief = root.path().join("brief.md");
    std::fs::write(
        &brief,
        "---\ntask-type: freeform\n---\nReview the committed change.",
    )
    .unwrap();
    let args = vec![
        "code-review".into(),
        "--input".into(),
        brief.to_string_lossy().into(),
        "--config".into(),
        config.to_string_lossy().into(),
    ];
    assert!(custody_git(&remote, &["for-each-ref", "refs/review-history/"]).is_empty());
    for out in [
        None,
        Some(clone.join("review.md")),
        Some(root.path().join("review.md")),
    ] {
        let mut command = args.clone();
        if let Some(path) = &out {
            command.extend(["--out".into(), path.to_string_lossy().into()]);
        }
        if out.is_none() {
            // Launch from clean clone A; every reviewer is configured for different clone B.
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", "cli_tests::review_history_workflow_without_checkpoint_or_out_archives_exact_revision", "--nocapture"])
                    .current_dir(&launch_clone)
                    .env("A2A_TEST_REVIEW_ARGS", serde_json::to_string(&command).unwrap())
                    .output().unwrap();
            assert!(
                result.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
            assert!(!launch_clone
                .join(".git/a2a-bridge/review-history.json")
                .exists());
            assert!(custody_git(&launch_clone, &["status", "--porcelain"]).is_empty());
        } else {
            // Cargo's nongit launch directory exercises the other source-selection case.
            Box::pin(run_workflow_cmd(&command)).await.unwrap();
        }
        if let Some(path) = out {
            assert!(path.is_file());
            let sidecar = run_workflow_brief_lint_artifact_path(&path);
            assert!(sidecar.is_file());
            std::fs::remove_file(path).unwrap();
            std::fs::remove_file(sidecar).unwrap();
        }
    }
    let configured = std::fs::read_to_string(&config).unwrap();
    let shipped_ids = shipped_review_workflows();
    for id in &shipped_ids {
        std::fs::write(
            &config,
            configured.replace("id = \"code-review\"", &format!("id = {id:?}")),
        )
        .unwrap();
        let mut command = args.clone();
        command[0] = id.clone();
        run_workflow_cmd(&command).await.unwrap();
    }

    std::fs::write(
        &config,
        format!(
            r#"{configured}
[[agents]]
id = "second"
cmd = "python3"
args = ["{}"]
session_cwd = "{}"
[[workflows.nodes]]
id = "second"
agent = "second"
prompt_file = "prompt.md"
inputs = ["review"]
"#,
            adapter.display(),
            source.display()
        ),
    )
    .unwrap();
    assert!(run_workflow_cmd(&args)
        .await
        .unwrap_err()
        .to_string()
        .contains("multiple admitted checkouts"));
    // Neither a review-looking id, typed brief nor [review].workflow makes a local run a review.
    let refs_before = custody_git(&remote, &["for-each-ref", "refs/review-history/"]);
    let nonreview = configured.replace("review = true", "review = false")
        + "\n[review]\nworkflow='code-review'\n";
    std::fs::write(&config, nonreview).unwrap();
    std::fs::write(&brief, "---\ntask-type: code-review\n---\n# Review\n\n## Description\nCheck the change.\n\n## Acceptance Criteria\nReport findings.\n").unwrap();
    // The fake reviewer must use the original cwd and skip its snapshot assertions.
    let nonreview = std::fs::read_to_string(&config)
        .unwrap()
        .replace("\"review\",", "\"preview\",");
    std::fs::write(&config, nonreview).unwrap();
    std::fs::write(clone.join("untracked"), "dirty").unwrap();
    run_workflow_cmd(&args).await.unwrap();
    assert_eq!(
        custody_git(&remote, &["for-each-ref", "refs/review-history/"]),
        refs_before
    );
    std::fs::remove_file(clone.join("untracked")).unwrap();
    std::fs::write(
        &brief,
        "---\ntask-type: freeform\n---\nReview the committed change.",
    )
    .unwrap();
    // A custom local review is designated on the workflow itself, without [review].workflow.
    std::fs::write(
        &config,
        configured.replace("id = \"code-review\"", "id = \"audit\""),
    )
    .unwrap();
    let mut audit_args = args.clone();
    audit_args[0] = "audit".into();
    run_workflow_cmd(&audit_args).await.unwrap();
    std::fs::write(&config, configured).unwrap();
    std::fs::write(clone.join("untracked"), "dirty").unwrap();
    assert!(run_workflow_cmd(&args)
        .await
        .unwrap_err()
        .to_string()
        .contains("clean checkout"));
    std::fs::remove_file(clone.join("untracked")).unwrap();
    #[cfg(unix)]
    {
        let outside = root.path().join("outside");
        std::fs::write(&outside, "outside").unwrap();
        std::os::unix::fs::symlink(&outside, clone.join("escape")).unwrap();
        custody_git(&clone, &["add", "escape"]);
        custody_git(
            &clone,
            &["commit", "-qm", "escaping symlink review fixture"],
        );
        let error = run_workflow_cmd(&args).await.unwrap_err().to_string();
        assert!(error.contains("symlink escapes snapshot"), "{error}");
        custody_git(&clone, &["rm", "escape"]);
        custody_git(&clone, &["commit", "-qm", "remove escaping symlink"]);
    }
    custody_git(&clone, &["remote", "remove", "origin"]);
    assert!(run_workflow_cmd(&args)
        .await
        .unwrap_err()
        .to_string()
        .contains("no origin"));
    assert_eq!(
        std::fs::read_to_string(root.path().join("prompts.log"))
            .unwrap()
            .lines()
            .count(),
        5 + shipped_ids.len()
    );
    let bytes = std::fs::read(clone.join(".git/a2a-bridge/review-history.json")).unwrap();
    let records: Vec<bridge_controller::evidence::ReviewRevision> =
        serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        records.len(),
        4 + shipped_ids.len() + usize::from(cfg!(unix))
    );
    assert_eq!(records[3 + shipped_ids.len()].workflow, "audit");
    let record = &records[0];
    assert_eq!(record.workflow, "code-review");
    assert_eq!(record.verdict, "Approve");
    assert_eq!(record.findings_summary, "standalone review");
    assert_eq!(
        custody_git(&remote, &["rev-parse", &record.reference]),
        record.reviewed_sha
    );
    let archive = evidence
        .join(bridge_controller::evidence::repo_key(&source).unwrap())
        .join(format!("{}.tar.gz", records.last().unwrap().run_id));
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(
        std::fs::File::open(archive).unwrap(),
    ));
    let manifest = archive
        .entries()
        .unwrap()
        .map(|e| e.unwrap())
        .find(|e| e.path().unwrap().as_ref() == Path::new("manifest.json"))
        .unwrap();
    let manifest: bridge_controller::evidence::Manifest =
        serde_json::from_reader(manifest).unwrap();
    assert_eq!(
        serde_json::to_value(&manifest.review_history).unwrap(),
        serde_json::to_value(&records).unwrap()
    );
    for (index, id) in shipped_ids.iter().enumerate() {
        let record = &records[3 + index];
        assert_eq!(&record.workflow, id);
        assert_eq!(record.status, "completed");
        assert_eq!(record.verdict, "Approve");
        assert_eq!(record.findings_summary, "standalone review");
        assert_eq!(
            custody_git(&remote, &["rev-parse", &record.reference]),
            record.reviewed_sha
        );
    }
}

#[tokio::test]
async fn custody_precedes_first_review_and_resumed_review_after_unrecorded_amend() {
    use tweak::TweakEffects;
    let (_root, source, clone, remote) = custody_fixture();
    std::fs::write(clone.join(".git/A2A_TASK.md"), "task").unwrap();
    let state = Arc::new(ReviewTelemetryState::default());
    let executor =
        bridge_workflow::executor::WorkflowExecutor::new(Arc::new(ReviewTelemetryRegistry {
            backend: Arc::new(ReviewTelemetryBackend {
                state: state.clone(),
            }),
        }));
    let workflow = bridge_core::ids::WorkflowId::parse("implement-review").unwrap();
    let graph = Arc::new(bridge_workflow::graph::WorkflowGraph {
        id: workflow.clone(),
        nodes: vec![bridge_workflow::graph::WorkflowNode {
            model: None,
            effort: None,
            mode: None,
            id: bridge_core::ids::NodeId::parse("review").unwrap(),
            agent: bridge_core::ids::AgentId::parse("codex").unwrap(),
            prompt_template: "{{input}}".into(),
            inputs: vec![],
            retry: None,
            harvest_sanitization: None,
        }],
        panel: None,
        controls: None,
    });
    let workflows = std::collections::HashMap::from([(workflow.clone(), graph)]);
    let review_cfg = Some(Ok(config::ReviewConfig {
        workflow,
        max_output_bytes: 16384,
        timeout: Duration::from_secs(2),
        slice_cmd: "/unused/prism".into(),
        slice_timeout: Duration::from_millis(1),
        slice_max_bytes: 1024,
        light_max_lines: 1,
        light_max_files: 1,
        thorough_min_lines: 100,
        thorough_min_files: 100,
        default_depth: review::Depth::Forced(review::Tier::Standard),
    }));
    let clone_cwd = bridge_core::SessionCwd::parse(clone.to_str().unwrap()).unwrap();
    let session = bridge_core::ids::SessionId::parse("custody-review").unwrap();
    let runner = ScopeProbeRunner {
        turns: vec![],
        calls: Default::default(),
        kinds: Default::default(),
    };
    let run = bridge_core::run_identity::RunHandle {
        instance_id: "run0".into(),
        host: "h".into(),
        lease: "/l/run0.lock".into(),
        start: "0".into(),
    };
    let cfg = bridge_controller::custody_push::CustodyConfig::default();
    for resumed in [false, true] {
        if resumed {
            custody_git(
                &clone,
                &[
                    "-c",
                    "user.name=bot",
                    "-c",
                    "user.email=bot@example.invalid",
                    "commit",
                    "--amend",
                    "-qm",
                    "amended",
                ],
            );
        }
        let ck = implement_resume::load_checkpoint(&clone).unwrap();
        implement_resume::validate_resumable(&ck).unwrap();
        let sha = implement_resume::reconcile_head(&clone, &ck).unwrap();
        *state.custody_expected.lock().unwrap() = Some((remote.clone(), sha.clone()));
        // Rebuild the production effects exactly as a resumed process does.
        let mut effects = ProdEffects {
            verify_cfg: &None,
            profile: None,
            review_cfg: &review_cfg,
            custody_cfg: &cfg,
            evidence_cfg: &bridge_controller::evidence::EvidenceConfig {
                path: Some(clone.parent().unwrap().join("evidence")),
                ..Default::default()
            },
            wf_map: &workflows,
            executor: &executor,
            runner: &runner,
            impl_session: &session,
            fix_template: None,
            clone_cwd: &clone_cwd,
            repo: &source,
            task: "task",
            base_sha: &ck.base_commit,
            task_id: "impl-test",
            telemetry: ImplementAttemptTelemetry::new("custody"),
            repository_ordinal: 0,
            last_head_sha: None,
            depth: review::Depth::Forced(review::Tier::Standard),
            run: &run,
            verify_owner: "owner",
        };
        let (outcome, _) = effects
            .review(1, &sha, &verify::VerifyOutcome::NotConfigured)
            .await;
        assert!(
            matches!(
                outcome,
                review::ReviewOutcome::Ran {
                    verdict: review::Verdict::Approve,
                    ..
                }
            ),
            "{outcome:?}"
        );
        assert_eq!(
            implement_resume::load_custody(&clone)
                .unwrap()
                .unwrap()
                .normal
                .last_pushed_sha,
            Some(sha)
        );
    }
}

#[test]
fn validate_clone_config_extra_keys_rejects_wildcards_and_empty_keys() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("config.toml");
    let base = "default='x'\n[[agents]]\nid='x'\ncmd='echo'\n[server]\n";
    for keys in ["['']", "['branch.*.merge']", "['remote.?.url']"] {
        let result = validate_config_contents(
            &path,
            &format!("{base}\n[implement]\nclone_config_extra_keys={keys}\n"),
            ExamplesPolicy::Off,
            &[],
            ValidationScope::Full,
        );
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("clone_config_extra_keys"));
    }
    validate_config_contents(
        &path,
        &format!("{base}\n[implement]\nclone_config_extra_keys=['core.autocrlf']\n"),
        ExamplesPolicy::Off,
        &[],
        ValidationScope::Full,
    )
    .unwrap();
}

#[cfg(unix)]
fn clone_entry_fixture(
    mode: &str,
    state: &str,
    opt_out: bool,
) -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let (root, source, clone, _) = custody_fixture();
    if mode != "resume" {
        let mut ck = implement_resume::load_checkpoint(&clone).unwrap();
        ck.phase = implement_resume::ImplementPhase::Approved;
        implement_resume::save_checkpoint(&clone, &ck).unwrap();
    }
    implement_resume::record_container_run(&clone, "prior-process-run").unwrap();
    let runtime = root.path().join("runtime");
    std::fs::write(
            &runtime,
            r#"#!/bin/sh
[ "$#" -eq 0 ] && exit 0
printf '%s\n' "$*" >> "$(dirname "$0")/runtime-log"
[ "$1" = ps ] || exit 9
if [ "$A2A_TEST_CLONE_ENTRY_MODE" = sugar ]; then
  A2A_TEST_CLONE_ENTRY_MODE=probe "$A2A_TEST_EXECUTABLE" --exact cli_tests::clone_entry_child --quiet >&2 || exit 10
fi
case "$*" in *label=a2a.owner=*) exit 0;; esac
state="$(cat "$(dirname "$0")/container-state")"
case "$state" in
  present)
    label="$(cat "$(dirname "$0")/canonical-label")"
    for arg in "$@"; do
      if [ "$arg" = "$label" ]; then echo surviving-container; break; fi
    done ;;
  recorded) case "$*" in *label=a2a.run=prior-process-run*) echo surviving-container;; esac ;;
  unavailable) exit 7 ;;
  absent) ;;
  *) exit 8 ;;
esac
"#,
        )
        .unwrap();
    std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o755)).unwrap();
    warm_up_script(&runtime);
    std::fs::write(root.path().join("container-state"), state).unwrap();
    std::fs::write(
        root.path().join("canonical-label"),
        format!("label=a2a.cwd={}", clone.canonicalize().unwrap().display()),
    )
    .unwrap();
    std::fs::write(clone.join(".git/A2A_TASK.md"), "fixture task").unwrap();
    let config = root.path().join("config.toml");
    std::fs::write(&config, format!(
            "default='writer'\nallowed_cwd_root='{}'\n[[agents]]\nid='writer'\nkind='container_rw'\ncmd='codex-acp'\n[agents.sandbox]\nruntime='{}'\nimage='fake'\nmount='{}'\naccess='rw'\negress='open'\n[server]\n[implement]\nclone_config_guard={}\n[evidence]\npath='{}'\n",
            root.path().display(), runtime.display(), root.path().display(), !opt_out, root.path().join("evidence").display(),
        )).unwrap();
    (root, source, clone, config)
}

#[cfg(unix)]
fn clone_entry_output(config: &Path, mode: &str, trace: &Path) -> std::process::Output {
    std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "cli_tests::clone_entry_child", "--nocapture"])
        .env("A2A_TEST_CLONE_ENTRY_CONFIG", config)
        .env("A2A_TEST_CLONE_ENTRY_MODE", mode)
        .env("A2A_TEST_EXECUTABLE", std::env::current_exe().unwrap())
        .env("GIT_TRACE", trace)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap()
}

#[cfg(unix)]
#[test]
fn clone_entry_resume_and_merge_refuse_survivors_and_runtime_errors_before_any_git() {
    for mode in ["resume", "merge"] {
        for state in ["present", "recorded", "unavailable"] {
            let (root, _, clone, config) = clone_entry_fixture(mode, state, false);
            let trace = root.path().join("git-trace");
            let output = clone_entry_output(&config, mode, &trace);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(1), "{mode} {state}: {stderr}");
            assert!(
                stderr.contains(if state == "unavailable" {
                    "cannot query container runtime"
                } else {
                    "still present or running"
                }),
                "{stderr}"
            );
            assert!(
                std::fs::read_to_string(trace)
                    .unwrap_or_default()
                    .is_empty(),
                "host Git ran before entry refusal"
            );
            assert!(clone.exists());
            let log = std::fs::read_to_string(root.path().join("runtime-log")).unwrap();
            assert!(log.contains(&format!(
                "label=a2a.cwd={}",
                clone.canonicalize().unwrap().display()
            )));
            assert!(
                !log.contains("rm "),
                "merge must never reap; resume fake recovery cannot remove the survivor"
            );
            if mode == "resume" {
                assert!(
                    log.find("label=a2a.owner=").unwrap() < log.find("label=a2a.cwd=").unwrap(),
                    "recovery must precede confirmation"
                );
            } else {
                assert!(!log.contains("label=a2a.owner="), "merge must only inspect");
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn clone_entry_symlinked_quarantine_without_run_record_queries_canonical_label() {
    for mode in ["resume", "merge"] {
        for state in ["present", "absent"] {
            let (root, _, clone, config) = clone_entry_fixture(mode, state, false);
            let quarantine = clone.parent().unwrap();
            let target = root.path().join("quarantine");
            std::fs::rename(quarantine, &target).unwrap();
            std::os::unix::fs::symlink(&target, quarantine).unwrap();
            std::fs::remove_file(clone.join(".git/a2a-bridge/container-runs.json")).unwrap();
            let canonical_clone = clone.canonicalize().unwrap();
            assert_ne!(clone, canonical_clone);
            let label = format!("label=a2a.cwd={}", canonical_clone.display());
            std::fs::write(root.path().join("canonical-label"), &label).unwrap();
            let trace = root.path().join("git-trace");
            let output = clone_entry_output(&config, mode, &trace);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let git_trace = std::fs::read_to_string(trace).unwrap_or_default();
            if state == "present" {
                assert_eq!(output.status.code(), Some(1), "{mode}: {stderr}");
                assert!(stderr.contains("still present or running"), "{stderr}");
                assert!(git_trace.is_empty(), "host Git ran before entry refusal");
                assert!(clone.exists());
            } else {
                if mode == "resume" {
                    assert_eq!(output.status.code(), Some(1), "{stderr}");
                    assert!(stderr.contains("unknown workflow \"e\""), "{stderr}");
                } else {
                    assert!(output.status.success(), "{stderr}");
                }
                assert!(
                    !git_trace.is_empty(),
                    "absent container must allow host Git"
                );
            }
            let log = std::fs::read_to_string(root.path().join("runtime-log")).unwrap();
            assert!(log.contains(&label), "{log}");
            assert!(!log.contains("label=a2a.run="), "run record was deleted");
            assert!(!log.contains("rm "), "the survivor cannot be removed");
            if mode == "resume" {
                assert!(
                    log.find("label=a2a.owner=").unwrap() < log.find(&label).unwrap(),
                    "recovery must precede confirmation"
                );
            } else {
                assert!(!log.contains("label=a2a.owner="), "merge must only inspect");
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn clone_entry_missing_runtime_refuses_before_any_git() {
    for mode in ["resume", "merge"] {
        let (root, _, clone, config) = clone_entry_fixture(mode, "absent", false);
        std::fs::write(
            &config,
            format!(
                "default='x'\nallowed_cwd_root='{}'\n[[agents]]\nid='x'\ncmd='echo'\n[server]\n",
                root.path().display()
            ),
        )
        .unwrap();
        let trace = root.path().join("git-trace");
        let output = clone_entry_output(&config, mode, &trace);
        assert_eq!(output.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&output.stderr).contains("no runtime configured"));
        assert!(std::fs::read_to_string(trace)
            .unwrap_or_default()
            .is_empty());
        assert!(clone.exists());
    }
}

#[cfg(unix)]
#[test]
fn clone_entry_ordinary_resume_and_merge_and_opt_out_work() {
    for mode in ["resume", "merge"] {
        for opt_out in [false, true] {
            let (root, source, clone, config) =
                clone_entry_fixture(mode, if opt_out { "present" } else { "absent" }, opt_out);
            if opt_out {
                custody_git(&clone, &["config", "core.autocrlf", "false"]);
            }
            let trace = root.path().join("git-trace");
            let output = clone_entry_output(&config, mode, &trace);
            let stderr = String::from_utf8_lossy(&output.stderr);
            if mode == "resume" {
                assert_eq!(output.status.code(), Some(1), "{stderr}");
                assert!(
                    stderr.contains("unknown workflow \"e\""),
                    "resume must pass reconciliation: {stderr}"
                );
            } else {
                assert!(output.status.success(), "{stderr}");
                assert_eq!(custody_git(&source, &["show", "release:work"]), "work");
                assert!(!clone.exists());
            }
            assert!(!std::fs::read_to_string(trace).unwrap().is_empty());
            assert_eq!(
                stderr
                    .matches(bridge_controller::clone_config::OPT_OUT_WARNING)
                    .count(),
                usize::from(opt_out),
                "{stderr}"
            );
            let log = std::fs::read_to_string(root.path().join("runtime-log")).unwrap_or_default();
            if opt_out {
                assert!(log.is_empty());
            } else {
                assert!(log.contains("label=a2a.run=prior-process-run"));
            }
        }
    }
}

#[cfg(unix)]
struct EntryWriterBackend(PathBuf);
#[cfg(unix)]
#[async_trait::async_trait]
impl bridge_core::ports::AgentBackend for EntryWriterBackend {
    fn resource_flight_v1(
        &self,
    ) -> Result<bridge_core::ports::BackendResourceFlightV1, BridgeError> {
        Ok(bridge_core::ports::BackendResourceFlightV1::LegacyV2)
    }
    async fn set_host_custody(&self, _: bool) -> Result<(), BridgeError> {
        let clone = self.0.parent().unwrap().join(".a2a-implement/impl-test");
        assert!(implement_resume::acquire_operation_lock(&clone).is_err());
        Ok(())
    }
    async fn prompt(
        &self,
        _: &bridge_core::ids::SessionId,
        _: Vec<bridge_core::domain::Part>,
    ) -> Result<bridge_core::ports::BackendStream, BridgeError> {
        panic!("no provider turns")
    }
    async fn cancel(&self, _: &bridge_core::ids::SessionId) -> Result<(), BridgeError> {
        Ok(())
    }
    async fn retire(&self) -> Result<(), BridgeError> {
        let clone = self.0.parent().unwrap().join(".a2a-implement/impl-test");
        assert!(implement_resume::acquire_operation_lock(&clone).is_err());
        std::fs::write(&self.0, "absent").unwrap();
        Ok(())
    }
}
#[cfg(unix)]
#[async_trait::async_trait]
impl resilient::WarmRebuild for EntryWriterBackend {
    async fn rebuild(&self) -> Result<Arc<dyn AgentBackend>, BridgeError> {
        panic!("no rebuilds")
    }
}

#[cfg(unix)]
#[test]
fn clone_entry_implement_merge_confirms_absence_after_warm_loop_retires_writer() {
    let (root, source, clone, config) = clone_entry_fixture("sugar", "present", false);
    let output = clone_entry_output(&config, "sugar", &root.path().join("git-trace"));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(root.path().join("container-state")).unwrap(),
        "absent"
    );
    assert!(!clone.exists());
    assert_eq!(custody_git(&source, &["show", "release:work"]), "work");
    assert!(std::fs::read_to_string(root.path().join("runtime-log"))
        .unwrap()
        .contains("label=a2a.run=prior-process-run"));
}

/// Exercise the CLI boundary in another process, so flock contention cannot accidentally
/// pass because a mock or a process-local mutex shares state with the implementation.
#[cfg(unix)]
#[test]
fn fresh_clone_holds_operation_lock_before_git_and_releases_on_failure() {
    use std::os::unix::fs::PermissionsExt;
    struct ChildGuard(Option<std::process::Child>, PathBuf);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            // Unblock Git before joining, including when an assertion catches a regression.
            let _ = std::fs::write(&self.1, "");
            if let Some(child) = self.0.as_mut() {
                let _ = child.wait();
            }
        }
    }
    for fail_clone in [false, true] {
        let (root, source, _, config) = clone_entry_fixture("resume", "absent", false);
        let mut raw = std::fs::read_to_string(&config).unwrap();
        raw.push_str("\n[storage]\nadmission_floor_gib=0\n");
        std::fs::write(&config, raw).unwrap();
        let task = root.path().join("task.md");
        std::fs::write(
            &task,
            "---\ntask-type: freeform\n---\nImplement the fixture task.\n",
        )
        .unwrap();
        let scripts = root.path().join("scripts");
        std::fs::create_dir(&scripts).unwrap();
        let git = scripts.join("git");
        let real_git = std::process::Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap();
        let real_git = String::from_utf8(real_git.stdout).unwrap();
        std::fs::write(
            &git,
            r#"#!/bin/sh
[ "$#" -eq 0 ] && exit 0
if [ "$1" = clone ]; then
  for arg in "$@"; do dest="$arg"; done
  printf '%s' "$dest" > "$A2A_TEST_BARRIER/clone-dest.tmp"
  mv "$A2A_TEST_BARRIER/clone-dest.tmp" "$A2A_TEST_BARRIER/clone-dest"
  remaining=1000
  while [ ! -f "$A2A_TEST_BARRIER/continue" ]; do
    [ "$remaining" -gt 0 ] || exit 98
    remaining=$((remaining - 1))
    sleep 0.01
  done
  [ "$A2A_TEST_FAIL_CLONE" = true ] && exit 99
fi
exec "$A2A_TEST_REAL_GIT" "$@"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o700)).unwrap();
        warm_up_script(&git);
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "cli_tests::clone_entry_child", "--nocapture"])
            .env("A2A_TEST_CLONE_ENTRY_CONFIG", &config)
            .env("A2A_TEST_CLONE_ENTRY_MODE", "fresh")
            .env("A2A_TEST_BARRIER", root.path())
            .env("A2A_TEST_FAIL_CLONE", fail_clone.to_string())
            .env("A2A_TEST_REAL_GIT", real_git.trim())
            .env(
                "PATH",
                format!("{}:{}", scripts.display(), std::env::var("PATH").unwrap()),
            )
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut child = ChildGuard(Some(child), root.path().join("continue"));
        let barrier = root.path().join("clone-dest");
        let started = std::time::Instant::now();
        while !barrier.exists() {
            if child.0.as_mut().unwrap().try_wait().unwrap().is_some() {
                let output = child.0.take().unwrap().wait_with_output().unwrap();
                panic!(
                    "fresh CLI exited before cloning: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            assert!(started.elapsed() < Duration::from_secs(15));
            std::thread::sleep(Duration::from_millis(10));
        }
        let clone = PathBuf::from(std::fs::read_to_string(barrier).unwrap());
        assert!(!clone.exists(), "barrier must precede clone creation");
        assert_run_operation_busy(&clone, &config);
        std::fs::write(root.path().join("continue"), "").unwrap();
        let output = child.0.take().unwrap().wait_with_output().unwrap();
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(if fail_clone {
                "git clone failed"
            } else {
                "unknown workflow"
            }),
            "{stderr}"
        );
        assert_eq!(clone.exists(), !fail_clone);
        assert!(implement_resume::acquire_operation_lock(&clone).is_ok());
        assert!(source.exists());
    }
}

#[cfg(unix)]
#[test]
fn fresh_base_resolution_failure_releases_lock_without_creating_clone() {
    let (root, _, _, config) = clone_entry_fixture("resume", "absent", false);
    let mut raw = std::fs::read_to_string(&config).unwrap();
    raw.push_str("\n[storage]\nadmission_floor_gib=0\n");
    std::fs::write(&config, raw).unwrap();
    std::fs::write(root.path().join("task.md"), valid_implement_task_spec()).unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "cli_tests::clone_entry_child", "--nocapture"])
        .env("A2A_TEST_CLONE_ENTRY_CONFIG", &config)
        .env("A2A_TEST_CLONE_ENTRY_MODE", "fresh")
        .env("A2A_TEST_FRESH_BAD_BASE", "1")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("base-ref"), "{stderr}");
    let implement_root = root.path().join(".a2a-implement");
    let locks: Vec<_> =
        std::fs::read_dir(implement_root.join(implement_resume::OPERATION_LOCK_DIR))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
    assert_eq!(locks.len(), 1);
    let clone = implement_root.join(locks[0].file_stem().unwrap());
    assert!(!clone.exists());
    assert!(implement_resume::acquire_operation_lock(&clone).is_ok());
}

#[cfg(unix)]
fn assert_run_operation_busy(clone: &Path, config: &Path) {
    use storage_reap::ReapEnv;
    let id = clone.file_name().unwrap().to_str().unwrap();
    assert!(implement_resume::acquire_operation_lock(clone).is_err());
    assert!(matches!(
        HostReapEnv.acquire_operation_lock(clone.parent().unwrap(), id),
        Err(storage_reap::LockFailure::Contended)
    ));
    let other = clone.with_file_name("different-run");
    assert!(implement_resume::acquire_operation_lock(&other).is_ok());
    if !clone.exists() {
        return; // CLI resolution requires an existing clone; the persistent lock does not.
    }
    for mode in ["resume", "merge"] {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "cli_tests::clone_entry_child", "--nocapture"])
            .env("A2A_TEST_CLONE_ENTRY_CONFIG", config)
            .env("A2A_TEST_CLONE_ENTRY_MODE", mode)
            .env("A2A_TEST_CLONE_ENTRY_ID", id)
            .output()
            .unwrap();
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("busy") || stderr.contains("holds this run"),
            "{mode}: {stderr}"
        );
    }
}

#[cfg(unix)]
#[test]
fn merge_admission_error_holds_custody_until_run_end_cleanup_finishes() {
    use bridge_core::liveness::LeaseProbe;
    use std::os::unix::fs::PermissionsExt;
    struct ChildGuard(Option<std::process::Child>, PathBuf);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = std::fs::write(&self.1, "");
            if let Some(child) = self.0.as_mut() {
                let _ = child.wait();
            }
        }
    }
    for failure in ["runtime", "survivor", "config"] {
        let (root, source, clone, config) = clone_entry_fixture("merge", "absent", false);
        let runtime = root.path().join("admission-runtime");
        std::fs::write(
            &runtime,
            r#"#!/bin/sh
[ "$#" -eq 0 ] && exit 0
root="$(dirname "$0")"
case "$1" in
ps)
  case "$*" in
    *label=a2a.run=settlement-probe*)
      touch "$root/cleanup-started"
      remaining=1000
      while [ ! -f "$root/cleanup-continue" ]; do
        [ "$remaining" -gt 0 ] || exit 98
        remaining=$((remaining - 1))
        sleep 0.01
      done
      echo pending-container
      ;;
    *label=a2a.cwd=*)
      case "$A2A_TEST_ADMISSION_FAILURE" in
        runtime) exit 7 ;;
        survivor) echo surviving-writer ;;
        config) ;;
        *) exit 99 ;;
      esac
      ;;
  esac
  ;;
rm)
  [ "$2" = -f ] && [ "$3" = pending-container ] || exit 99
  touch "$root/cleanup-finished"
  ;;
*) exit 99 ;;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
        warm_up_script(&runtime);
        let checkpoint = implement_resume::checkpoint_path(&clone);
        let before = std::fs::read(&checkpoint).unwrap();
        let source_head = custody_git(&source, &["rev-parse", "HEAD"]);
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "cli_tests::clone_entry_child", "--nocapture"])
            .env("A2A_TEST_CLONE_ENTRY_CONFIG", &config)
            .env("A2A_TEST_CLONE_ENTRY_MODE", "merge-admission-error")
            .env("A2A_TEST_ADMISSION_FAILURE", failure)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let release = root.path().join("cleanup-continue");
        let mut child = ChildGuard(Some(child), release.clone());
        let started = std::time::Instant::now();
        while !root.path().join("cleanup-started").exists() {
            if child.0.as_mut().unwrap().try_wait().unwrap().is_some() {
                let output = child.0.take().unwrap().wait_with_output().unwrap();
                panic!(
                    "cleanup never started: {} {}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            assert!(started.elapsed() < Duration::from_secs(15));
            std::thread::sleep(Duration::from_millis(5));
        }
        // The production owner is now dropping after a real merge admission error. Its
        // synchronous container backstop is paused, so custody must still exclude contenders.
        assert_run_operation_busy(&clone, &config);
        let lease = root.path().join("leases/settlement-probe.lock");
        assert_eq!(
            bridge_core::liveness::FsLeaseProbe.try_state(lease.to_str().unwrap()),
            Some(false),
            "cleanup must remain alive to concurrent orphan recovery"
        );
        assert_eq!(std::fs::read(&checkpoint).unwrap(), before);
        assert!(!root.path().join("evidence").exists());
        assert!(!root.path().join("cleanup-finished").exists());
        std::fs::write(release, "").unwrap();
        let output = child.0.take().unwrap().wait_with_output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(1),
            "{} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(root.path().join("cleanup-finished").is_file());
        assert!(!lease.exists(), "settlement releases the liveness lease");
        assert!(implement_resume::acquire_operation_lock(&clone).is_ok());
        assert_eq!(std::fs::read(&checkpoint).unwrap(), before);
        assert_eq!(custody_git(&source, &["rev-parse", "HEAD"]), source_head);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn clone_entry_child() {
    let Some(config) = std::env::var_os("A2A_TEST_CLONE_ENTRY_CONFIG").map(PathBuf::from) else {
        return;
    };
    let mode = std::env::var("A2A_TEST_CLONE_ENTRY_MODE").unwrap();
    let id = std::env::var("A2A_TEST_CLONE_ENTRY_ID").unwrap_or_else(|_| "impl-test".into());
    let result = match mode.as_str() {
        "merge-admission-error" => {
            let root = config.parent().unwrap();
            let clone = root.join(".a2a-implement/impl-test");
            let cfg =
                config::RegistryConfig::parse(&std::fs::read_to_string(&config).unwrap()).unwrap();
            let mut owner = ImplementRunCustody::acquire(&clone).unwrap();
            owner.lease = Some(
                bridge_core::liveness::acquire_lease_in(&root.join("leases"), "settlement-probe")
                    .unwrap(),
            );
            let runtime = root.join("admission-runtime").to_str().unwrap().to_string();
            owner.run_end = Some(RunEndGuard {
                runtimes: vec![runtime.clone()],
                instance_id: "settlement-probe".into(),
            });
            let failure = std::env::var("A2A_TEST_ADMISSION_FAILURE").unwrap();
            let merge_cfg = (failure == "config").then(|| {
                Err(config::ConfigError::Registry(
                    "fixture merge config refusal".into(),
                ))
            });
            let error = merge_after_loop(
                true,
                implement_resume::ImplementPhase::Approved,
                merge_cfg,
                &cfg.custody,
                &cfg.evidence,
                &clone,
                root,
                Some("release"),
                &mut owner,
                &[runtime],
            )
            .await
            .unwrap_err();
            assert!(
                error.to_string().contains(match failure.as_str() {
                    "runtime" => "cannot query container runtime",
                    "survivor" => "still present or running",
                    "config" => "fixture merge config refusal",
                    _ => panic!("unknown failure"),
                }),
                "{error}"
            );
            Err(error)
        }
        "probe" => {
            assert_run_operation_busy(
                &config.parent().unwrap().join(".a2a-implement/impl-test"),
                &config,
            );
            Ok(())
        }
        "fresh" => {
            let root = config.parent().unwrap();
            let mut args = vec![
                "--input".into(),
                root.join("task.md").to_str().unwrap().into(),
                "--repo".into(),
                root.join("source").to_str().unwrap().into(),
                "--config".into(),
                config.to_str().unwrap().into(),
            ];
            if std::env::var_os("A2A_TEST_FRESH_BAD_BASE").is_some() {
                args.extend(["--base-ref".into(), "nonexistent-base-ref".into()]);
            }
            implement_cmd(&args).await
        }
        "resume" => implement_resume_cmd(&id, &config, false, None, None).await,
        "merge" => merge_cmd(&[id, "--config".into(), config.to_str().unwrap().into()]).await,
        "sugar" => {
            let root = config.parent().unwrap();
            let clone = root.join(".a2a-implement/impl-test");
            let ck = implement_resume::load_checkpoint(&clone).unwrap();
            let writer = Arc::new(EntryWriterBackend(root.join("container-state")));
            let session = bridge_core::ids::SessionId::parse("entry-test").unwrap();
            let runner = resilient::ResilientWarm::new(
                writer.clone(),
                writer,
                bridge_core::domain::SessionSpec {
                    config: bridge_core::domain::effective_config(&acp_entry("writer"), None),
                    cwd: None,
                },
                0,
                Arc::new(|| Ok(())),
            );
            let cwd = bridge_core::SessionCwd::parse(clone.to_str().unwrap()).unwrap();
            let mut checkpoint = implement_resume::ProdCheckpoint {
                clone: clone.clone(),
                ck: ck.clone(),
            };
            let custody = bridge_controller::custody_push::CustodyConfig::default();
            let raw = std::fs::read_to_string(&config).unwrap();
            let cfg = config::RegistryConfig::parse(&raw).unwrap();
            let evidence = cfg.evidence.clone();
            let snapshot = cfg.into_snapshot().unwrap();
            let runtimes = run_guard_runtimes(&snapshot, &config, None);
            let run = bridge_core::run_identity::RunHandle {
                instance_id: "prior-process-run".into(),
                host: "h".into(),
                lease: "/unused".into(),
                start: "0".into(),
            };
            let mut operation = ImplementRunCustody::acquire(&clone).unwrap();
            let terminal = run_warm_loop(
                &clone,
                &ck.source_repo,
                &ck.branch,
                "task",
                &ck.base_commit,
                &ck.task_id,
                ck.current_commit.clone().unwrap(),
                "work",
                "work",
                1,
                3,
                false,
                &runner,
                &session,
                &cwd,
                &None,
                None,
                &None,
                &std::collections::HashMap::new(),
                &bridge_workflow::executor::WorkflowExecutor::new(Arc::new(UnusedRegistry)),
                None,
                &mut checkpoint,
                &custody,
                review::Depth::Auto,
                ImplementAttemptTelemetry::new("entry-test"),
                &run,
                "owner",
                &evidence,
            )
            .await;
            assert_eq!(terminal, implement_resume::ImplementPhase::Approved);
            merge_after_loop(
                true,
                terminal,
                None,
                &custody,
                &evidence,
                &clone,
                root,
                Some("release"),
                &mut operation,
                &runtimes,
            )
            .await
        }
        _ => panic!("unknown entry mode"),
    };
    if let Err(error) = result {
        eprintln!("{error}");
        std::process::exit(1);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn operation_custody_survives_edit_verify_review_fix_and_writer_respawn() {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering};
    #[derive(Clone)]
    struct Writer {
        clone: PathBuf,
        config: PathBuf,
        turns: Arc<AtomicUsize>,
        events: Arc<std::sync::Mutex<Vec<&'static str>>>,
    }
    impl Writer {
        fn probe(&self, event: &'static str) {
            assert_run_operation_busy(&self.clone, &self.config);
            self.events.lock().unwrap().push(event);
        }
    }
    #[async_trait::async_trait]
    impl AgentBackend for Writer {
        fn resource_flight_v1(
            &self,
        ) -> Result<bridge_core::ports::BackendResourceFlightV1, BridgeError> {
            Ok(bridge_core::ports::BackendResourceFlightV1::LegacyV2)
        }
        async fn set_host_custody(&self, _: bool) -> Result<(), BridgeError> {
            self.probe("custody");
            Ok(())
        }
        async fn prompt(
            &self,
            _: &bridge_core::ids::SessionId,
            _: Vec<bridge_core::domain::Part>,
        ) -> Result<bridge_core::ports::BackendStream, BridgeError> {
            let turn = self.turns.fetch_add(1, Ordering::SeqCst);
            self.probe(if turn < 2 { "edit" } else { "fix" });
            if turn == 0 {
                return Err(BridgeError::AgentCrashed {
                    reason: "fixture death before edit".into(),
                });
            }
            std::fs::write(self.clone.join("work"), format!("turn {turn}\n")).unwrap();
            custody_git(&self.clone, &["add", "work"]);
            Ok(Box::pin(tokio_stream::iter(vec![Ok(
                bridge_core::ports::Update::Done {
                    stop_reason: "end_turn".into(),
                    prefix_attestation: Default::default(),
                },
            )])))
        }
        async fn cancel(&self, _: &bridge_core::ids::SessionId) -> Result<(), BridgeError> {
            self.probe("cancel");
            Ok(())
        }
        async fn retire(&self) -> Result<(), BridgeError> {
            self.probe("retire");
            Ok(())
        }
    }
    #[async_trait::async_trait]
    impl resilient::WarmRebuild for Writer {
        async fn rebuild(&self) -> Result<Arc<dyn AgentBackend>, BridgeError> {
            self.probe("rebuild");
            Ok(Arc::new(self.clone()))
        }
    }
    let (root, source, clone, config) = clone_entry_fixture("resume", "absent", false);
    let operation = ImplementRunCustody::acquire(&clone).unwrap();
    let writer = Arc::new(Writer {
        clone: clone.clone(),
        config: config.clone(),
        turns: Default::default(),
        events: Default::default(),
    });
    let reset_writer = writer.clone();
    let runner = resilient::ResilientWarm::new(
        writer.clone(),
        writer.clone(),
        bridge_core::domain::SessionSpec {
            config: bridge_core::domain::effective_config(&acp_entry("writer"), None),
            cwd: None,
        },
        1,
        Arc::new(move || {
            reset_writer.probe("reset");
            implement::reset_worktree_to_head(&reset_writer.clone)
        }),
    );
    let session = bridge_core::ids::SessionId::parse("lifecycle").unwrap();
    let telemetry = ImplementAttemptTelemetry::new("lifecycle");
    assert!(run_direct_implement_turn(&runner, &session, vec![], telemetry.as_ref()).await);
    runner.acquire_host_custody().await.unwrap();
    let mut ck = implement_resume::load_checkpoint(&clone).unwrap();
    let custody = bridge_controller::custody_push::CustodyConfig::default();
    let evidence = bridge_controller::evidence::EvidenceConfig {
        path: Some(root.path().join("evidence")),
        ..Default::default()
    };
    let (sha, message) = finish_initial_implement_action(
        implement::Action::Commit("lifecycle".into()),
        &clone,
        &ck,
        &custody,
        &evidence,
        &runner,
    )
    .await
    .unwrap()
    .unwrap();
    ck.current_commit = Some(sha.clone());
    ck.original_message = Some(message.clone());
    let mut checkpoint = implement_resume::ProdCheckpoint {
        clone: clone.clone(),
        ck: ck.clone(),
    };
    let state = Arc::new(ReviewTelemetryState::default());
    state.reject_once.store(true, Ordering::SeqCst);
    let review_writer = writer.clone();
    *state.probe.lock().unwrap() = Some(Arc::new(move || review_writer.probe("review")));
    let workflow = bridge_core::ids::WorkflowId::parse("implement-review").unwrap();
    let workflows = std::collections::HashMap::from([(
        workflow.clone(),
        Arc::new(bridge_workflow::graph::WorkflowGraph {
            id: workflow.clone(),
            nodes: vec![bridge_workflow::graph::WorkflowNode {
                model: None,
                effort: None,
                mode: None,
                id: bridge_core::ids::NodeId::parse("review").unwrap(),
                agent: bridge_core::ids::AgentId::parse("codex").unwrap(),
                prompt_template: "{{input}}".into(),
                inputs: vec![],
                retry: None,
                harvest_sanitization: None,
            }],
            panel: None,
            controls: None,
        }),
    )]);
    let review_cfg = Some(Ok(config::ReviewConfig {
        workflow,
        max_output_bytes: 16384,
        timeout: Duration::from_secs(10),
        slice_cmd: "/unused/prism".into(),
        slice_timeout: Duration::from_secs(2),
        slice_max_bytes: 1024,
        light_max_lines: 1,
        light_max_files: 1,
        thorough_min_lines: 100,
        thorough_min_files: 100,
        default_depth: review::Depth::Forced(review::Tier::Standard),
    }));
    let executor =
        bridge_workflow::executor::WorkflowExecutor::new(Arc::new(ReviewTelemetryRegistry {
            backend: Arc::new(ReviewTelemetryBackend { state }),
        }));
    let runtime = root.path().join("verify-runtime");
    // Each real verify invocation probes from a separate process while the writer is frozen.
    std::fs::write(&runtime, format!(r#"#!/bin/sh
[ "$#" -eq 0 ] && exit 0
[ "$1" = ps ] && exit 0
A2A_TEST_CLONE_ENTRY_CONFIG='{}' A2A_TEST_CLONE_ENTRY_MODE=probe '{}' --exact cli_tests::clone_entry_child >/dev/null || exit $?
case "$*" in
  *'remaining = before'*) printf '%s\n' '{{"before":0,"after":0,"proposed":0}}';;
esac
"#, config.display(), std::env::current_exe().unwrap().display())).unwrap();
    std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
    warm_up_script(&runtime);
    let verify = Some(Ok(verify::VerifyConfig {
        runtime: Some(runtime.to_str().unwrap().into()),
        image: "fake".into(),
        cache: "lifecycle".into(),
        egress: bridge_core::domain::EgressPolicy::Open,
    }));
    let mut profile = bridge_core::profile::rust_profile();
    profile.verify_commands.truncate(1);
    let run = bridge_core::run_identity::RunHandle {
        instance_id: "lifecycle".into(),
        host: "h".into(),
        lease: "/unused".into(),
        start: "0".into(),
    };
    let cwd = bridge_core::SessionCwd::parse(clone.to_str().unwrap()).unwrap();
    let terminal = run_warm_loop(
        &clone,
        &source,
        &ck.branch,
        "task",
        &ck.base_commit,
        &ck.task_id,
        sha,
        &message,
        "lifecycle",
        1,
        3,
        true,
        &runner,
        &session,
        &cwd,
        &verify,
        Some(&profile),
        &review_cfg,
        &workflows,
        &executor,
        Some("{{input}}".into()),
        &mut checkpoint,
        &custody,
        review::Depth::Forced(review::Tier::Standard),
        telemetry,
        &run,
        "owner",
        &evidence,
    )
    .await;
    assert_eq!(terminal, implement_resume::ImplementPhase::Approved);
    assert_eq!(writer.turns.load(Ordering::SeqCst), 3);
    let events = writer.events.lock().unwrap();
    for event in ["edit", "fix", "review", "reset", "rebuild", "retire"] {
        assert!(events.contains(&event), "missing {event}: {events:?}");
    }
    assert_eq!(events.iter().filter(|event| **event == "retire").count(), 2);
    drop(events);
    assert_eq!(
        implement_resume::load_checkpoint(&clone)
            .unwrap()
            .attempt_next,
        2
    );
    assert_run_operation_busy(&clone, &config);
    drop(operation);
    assert!(implement_resume::acquire_operation_lock(&clone).is_ok());
}

#[cfg(unix)]
#[tokio::test]
async fn terminal_orchestration_covers_phases_and_settles_despite_publication_failures() {
    if std::env::var_os("A2A_TEST_TERMINAL_MATRIX_CHILD").is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "cli_tests::terminal_orchestration_covers_phases_and_settles_despite_publication_failures", "--nocapture"])
                .env("A2A_TEST_TERMINAL_MATRIX_CHILD", "1")
                .output().unwrap();
        assert!(
            output.status.success(),
            "{} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("[evidence] warning: archive not published"),
            "{stderr}"
        );
        assert!(stderr.contains("[custody] warning:"), "{stderr}");
        return;
    }
    use implement_resume::ImplementPhase::*;
    for phase in [
        Approved,
        LoopStopped,
        Abort,
        NoCommitClean,
        NoCommitDirty,
        CommitFailed,
    ] {
        for failure in ["none", "archive", "push"] {
            let (root, source, clone, config) = clone_entry_fixture("resume", "present", false);
            let remote = root.path().join("backup.git");
            let operation = ImplementRunCustody::acquire(&clone).unwrap();
            let worktree_guard = bridge_worktree::sweep::WorktreeRunEndGuard::new(
                root.path().to_string_lossy().into_owned(),
                "terminal-fixture".into(),
            );
            let mut ck = implement_resume::load_checkpoint(&clone).unwrap();
            ck.current_commit = None;
            ck.original_message = None;
            std::fs::remove_file(implement_resume::checkpoint_path(&clone)).unwrap();
            let initial_head = implement::head_sha(&clone).unwrap();
            let dirty = matches!(phase, Abort | NoCommitDirty | CommitFailed);
            if phase != NoCommitClean {
                std::fs::write(clone.join("work"), "tracked agent work\n").unwrap();
                if !dirty || phase == CommitFailed {
                    custody_git(&clone, &["add", "work"]);
                }
            }
            if dirty {
                std::fs::write(clone.join("leftover"), "untracked agent work\n").unwrap();
            }
            if phase == CommitFailed {
                // A deterministic initial commit failure, without disturbing snapshot Git.
                std::fs::remove_file(clone.join(".git/COMMIT_EDITMSG")).unwrap();
                std::fs::create_dir(clone.join(".git/COMMIT_EDITMSG")).unwrap();
                // Commit populates Git's cache-tree extension even when opening the message
                // fails. Prime that bookkeeping before checking finalization's byte preservation.
                custody_git(&clone, &["write-tree"]);
            }
            let index_before = std::fs::read(clone.join(".git/index")).unwrap();
            let status_before = custody_git(&clone, &["status", "--porcelain"]);
            let mut evidence = bridge_controller::evidence::EvidenceConfig {
                path: Some(root.path().join("evidence")),
                ..Default::default()
            };
            if failure == "archive" {
                let file = root.path().join("archive-blocker");
                std::fs::write(&file, "not a directory").unwrap();
                evidence.path = Some(file);
            }
            if failure == "push" {
                custody_git(
                    &source,
                    &[
                        "remote",
                        "set-url",
                        "origin",
                        "/nonexistent/a2a-test-remote",
                    ],
                );
            }
            let custody = bridge_controller::custody_push::CustodyConfig::default();
            let writer = Arc::new(EntryWriterBackend(root.path().join("container-state")));
            let runner = resilient::ResilientWarm::new(
                writer.clone(),
                writer,
                bridge_core::domain::SessionSpec {
                    config: bridge_core::domain::effective_config(&acp_entry("writer"), None),
                    cwd: None,
                },
                0,
                Arc::new(|| Ok(())),
            );
            runner.acquire_host_custody().await.unwrap();
            assert_run_operation_busy(&clone, &config);
            let action = implement::decide(
                phase != Abort,
                implement::head_guard(&clone, &ck.branch, &initial_head),
                implement::stage_state(&clone).unwrap(),
                ("fixture commit".into(), implement::CommitSource::Derived),
            );
            let result =
                finish_initial_implement_action(action, &clone, &ck, &custody, &evidence, &runner)
                    .await;
            if matches!(phase, Approved | LoopStopped) {
                let (sha, message) = result.unwrap().unwrap();
                ck.current_commit = Some(sha.clone());
                ck.original_message = Some(message.clone());
                ck.phase = FirstCommitCreated;
                implement_resume::save_checkpoint(&clone, &ck).unwrap();
                let mut checkpoint = implement_resume::ProdCheckpoint {
                    clone: clone.clone(),
                    ck: ck.clone(),
                };
                let session = bridge_core::ids::SessionId::parse("terminal-fixture").unwrap();
                let cwd = bridge_core::SessionCwd::parse(clone.to_str().unwrap()).unwrap();
                let run = bridge_core::run_identity::RunHandle {
                    instance_id: "terminal-fixture".into(),
                    host: "h".into(),
                    lease: "/unused".into(),
                    start: "0".into(),
                };
                let review = (phase == LoopStopped).then(|| {
                    Err(config::ConfigError::Registry(
                        "fixture review refusal".into(),
                    ))
                });
                let terminal = run_warm_loop(
                    &clone,
                    &source,
                    &ck.branch,
                    "task",
                    &ck.base_commit,
                    &ck.task_id,
                    sha,
                    &message,
                    "fixture commit",
                    1,
                    1,
                    false,
                    &runner,
                    &session,
                    &cwd,
                    &None,
                    None,
                    &review,
                    &std::collections::HashMap::new(),
                    &bridge_workflow::executor::WorkflowExecutor::new(Arc::new(UnusedRegistry)),
                    None,
                    &mut checkpoint,
                    &custody,
                    review::Depth::Auto,
                    ImplementAttemptTelemetry::new("terminal-fixture"),
                    &run,
                    "owner",
                    &evidence,
                )
                .await;
                assert_eq!(terminal, phase);
            } else {
                assert_eq!(result.is_err(), matches!(phase, Abort | CommitFailed));
                assert_eq!(implement::head_sha(&clone).unwrap(), initial_head);
                assert_eq!(
                    custody_git(&clone, &["status", "--porcelain"]),
                    status_before
                );
                assert_eq!(
                    std::fs::read(clone.join(".git/index")).unwrap(),
                    index_before
                );
            }
            settle_worktree_run_end(Some(&worktree_guard), ());
            assert!(worktree_guard.is_settled());
            assert_eq!(
                std::fs::read_to_string(root.path().join("container-state")).unwrap(),
                "absent"
            );
            assert_eq!(
                custody_git(&clone, &["branch", "--show-current"]),
                ck.branch
            );
            let saved = implement_resume::load_checkpoint(&clone).unwrap();
            assert_eq!(saved.phase, phase, "{failure}");
            assert_eq!(
                saved.current_commit.is_none(),
                !matches!(phase, Approved | LoopStopped)
            );
            let state = implement_resume::load_custody(&clone)
                .unwrap()
                .unwrap_or_default();
            assert_eq!(
                state.last_error.is_some(),
                failure == "push" && phase != NoCommitClean,
                "{phase:?} {failure}"
            );
            if dirty {
                assert_eq!(
                    std::fs::read_to_string(clone.join("work")).unwrap(),
                    "tracked agent work\n"
                );
                assert_eq!(
                    std::fs::read_to_string(clone.join("leftover")).unwrap(),
                    "untracked agent work\n"
                );
                if failure != "push" {
                    let snapshot = state.dirty.last_pushed_sha.unwrap();
                    assert_eq!(
                        custody_git(&remote, &["show", &format!("{snapshot}:work")]),
                        "tracked agent work"
                    );
                    assert_eq!(
                        custody_git(&remote, &["show", &format!("{snapshot}:leftover")]),
                        "untracked agent work"
                    );
                }
            } else {
                assert!(state.dirty.last_pushed_sha.is_none());
            }
            let archive = evidence
                .path
                .as_ref()
                .unwrap()
                .join(bridge_controller::evidence::repo_key(&source).unwrap())
                .join(format!("{}.tar.gz", ck.task_id));
            assert_eq!(archive.is_file(), failure != "archive");
            assert_run_operation_busy(&clone, &config);
            drop(operation);
            assert!(implement_resume::acquire_operation_lock(&clone).is_ok());
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn resume_busy_writes_nothing_and_dirty_refusal_preserves_progress() {
    let (root, _source, clone, config) = clone_entry_fixture("resume", "absent", false);
    std::fs::write(clone.join("leftover"), "agent work").unwrap();
    let path = implement_resume::checkpoint_path(&clone);
    let before = std::fs::read(&path).unwrap();
    let lock = implement_resume::acquire_operation_lock(&clone).unwrap();
    let error = implement_resume_cmd("impl-test", &config, false, None, None)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("busy"), "{error}");
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert!(implement_resume::load_custody(&clone).unwrap().is_none());
    assert!(
        !root.path().join("evidence").exists(),
        "busy resume must not archive"
    );
    drop(lock);
    let error = implement_resume_cmd("impl-test", &config, false, None, None)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("dirty worktree"), "{error}");
    let before: serde_json::Value = serde_json::from_slice(&before).unwrap();
    let mut after: serde_json::Value =
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert!(after.as_object_mut().unwrap().remove("custody").is_some());
    assert_eq!(after, before);
    assert!(implement_resume::load_custody(&clone)
        .unwrap()
        .unwrap()
        .dirty
        .last_pushed_sha
        .is_some());
    assert!(implement_resume::acquire_operation_lock(&clone).is_ok());
}

#[cfg(unix)]
#[tokio::test]
async fn custody_old_checkpoint_passes_real_resume_preflight() {
    let (_root, _source, clone, config) = clone_entry_fixture("resume", "absent", false);
    std::fs::remove_file(clone.join(".git/a2a-bridge/container-runs.json")).unwrap();
    // The real resume entry passes checkpoint decoding and HEAD reconciliation,
    // then stops at missing workflow admission, before any agent can spawn.
    let error = implement_resume_cmd("impl-test", &config, false, None, None)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("unknown workflow \"e\""),
        "{error}"
    );
    assert!(implement_resume::load_custody(&clone).unwrap().is_none());
    assert!(implement_resume::acquire_operation_lock(&clone).is_ok());
}

#[cfg(unix)]
#[test]
fn custody_old_checkpoint_merge_path_pushes_before_landing() {
    let (root, source, clone, config) = clone_entry_fixture("merge", "absent", false);
    // Retain the run ref so this legacy-checkpoint regression can inspect
    // publication after landing; cleanup is enabled by default.
    let mut config_text = std::fs::read_to_string(&config).unwrap();
    config_text.push_str("\n[custody]\ndelete_remote_on_merge = false\n");
    std::fs::write(&config, config_text).unwrap();
    let remote = root.path().join("backup.git");
    std::fs::remove_file(clone.join(".git/a2a-bridge/container-runs.json")).unwrap();
    let sha = custody_git(&clone, &["rev-parse", "HEAD"]);
    let path = implement_resume::checkpoint_path(&clone);
    let mut old: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    old["phase"] = "Approved".into();
    assert!(old.get("custody").is_none());
    std::fs::write(path, serde_json::to_vec(&old).unwrap()).unwrap();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "cli_tests::custody_merge_child", "--nocapture"])
        .env("CUSTODY_TEST_MERGE_CONFIG", &config)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{} {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        custody_git(&remote, &["rev-parse", "refs/heads/wip/impl-test"]),
        sha
    );
    assert!(
        !clone.exists(),
        "I3 deletes after custody and merged evidence pass"
    );
    assert_eq!(custody_git(&source, &["show", "release:work"]), "work");
}

#[tokio::test]
async fn custody_merge_child() {
    let Some(config) = std::env::var_os("CUSTODY_TEST_MERGE_CONFIG") else {
        return;
    };
    merge_cmd(&[
        "impl-test".into(),
        "--config".into(),
        config.to_str().unwrap().into(),
    ])
    .await
    .unwrap();
}

#[test]
fn evidence_validate_closed_vocabulary_defaults_and_constraints() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("config.toml");
    let base = "default = 'codex'\n[[agents]]\nid = 'codex'\ncmd = 'codex-acp'\n[server]\n";
    let validate = |evidence: &str| {
        validate_config_contents(
            &path,
            &format!("{base}\n[evidence]\n{evidence}"),
            ExamplesPolicy::Off,
            &[],
            ValidationScope::Full,
        )
    };
    validate("").unwrap();
    for kind in bridge_controller::evidence::KINDS {
        validate(&format!("include = ['{kind}']")).unwrap();
    }
    validate("include = []\nretain_days = 1\nmax_bytes_per_repo = 65536\npath = '/tmp/evidence'")
        .unwrap();
    for bad in [
        "include = ['plans']",
        "include = ['verify_logs']",
        "store = 'remote'",
        "path = 'relative'",
        "retain_days = 0",
        "retain_days = -1",
        "max_bytes_per_repo = 65535",
        "unknown = true",
    ] {
        assert!(validate(bad).is_err(), "{bad}");
    }
    let config = config::RegistryConfig::parse(base).unwrap();
    assert_eq!(config.evidence.include, ["spec", "final_review_summary"]);
    assert_eq!(config.evidence.retain_days, 30);
    assert_eq!(config.evidence.max_bytes_per_repo, 10485760);
}

#[test]
fn custody_validate_rejects_bad_values_and_unknown_keys() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("config.toml");
    let base = "default = 'codex'\n[[agents]]\nid = 'codex'\ncmd = 'codex-acp'\n[server]\n";
    let validate = |custody: &str| {
        validate_config_contents(
            &path,
            &format!("{base}\n[custody]\n{custody}"),
            ExamplesPolicy::Off,
            &[],
            ValidationScope::Full,
        )
    };
    validate("").unwrap();
    validate("push = false\nremote = 'backup'\nref_prefix = 'runs/'\ndelete_remote_on_merge = true\npush_timeout_secs = 1").unwrap();
    for bad in [
        "remote = ''",
        "ref_prefix = 'bad..ref/'",
        "ref_prefix = 'bad lock/'",
        "push_timeout_secs = 0",
        "push_timeout_secs = -1",
        "unknown = true",
    ] {
        assert!(validate(bad).is_err(), "{bad}");
    }
}

#[derive(Default)]
struct ReviewTelemetryState {
    activity_owned: std::sync::atomic::AtomicBool,
    evidence_bound: std::sync::atomic::AtomicBool,
    custody_expected: std::sync::Mutex<Option<(PathBuf, String)>>,
    probe: std::sync::Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    reject_once: std::sync::atomic::AtomicBool,
}

struct ReviewTelemetryBackend {
    state: Arc<ReviewTelemetryState>,
}

#[async_trait::async_trait]
impl bridge_core::ports::AgentBackend for ReviewTelemetryBackend {
    async fn prompt(
        &self,
        _session: &bridge_core::ids::SessionId,
        _parts: Vec<bridge_core::domain::Part>,
    ) -> Result<bridge_core::ports::BackendStream, BridgeError> {
        panic!("review must use the observer-bearing prompt seam")
    }

    async fn prompt_with_observers(
        &self,
        _session: &bridge_core::ids::SessionId,
        _parts: Vec<bridge_core::domain::Part>,
        observers: bridge_core::ports::BackendObservers,
    ) -> Result<bridge_core::ports::BackendStream, BridgeError> {
        if let Some(probe) = self.state.probe.lock().unwrap().as_ref() {
            probe();
        }
        let verdict = if self
            .state
            .reject_once
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            "REJECT"
        } else {
            "APPROVE"
        };
        if let Some((remote, sha)) = self.state.custody_expected.lock().unwrap().as_ref() {
            assert_eq!(
                custody_git(remote, &["rev-parse", "refs/heads/wip/impl-test"]),
                *sha,
                "the remote must contain HEAD before the reviewer receives its prompt"
            );
            assert!(
                custody_git(
                    remote,
                    &[
                        "for-each-ref",
                        "--format=%(objectname)",
                        "refs/review-history/impl-test/"
                    ]
                )
                .lines()
                .any(|oid| oid == sha),
                "the reviewed revision must have an immutable history ref before prompt dispatch"
            );
        }
        self.state.activity_owned.store(
            observers
                .activity
                .record(
                    bridge_core::attempt_activity::AttemptPhase::Provider,
                    bridge_core::attempt_activity::ActivityReason::MessageDelta,
                    1,
                )
                .is_some(),
            std::sync::atomic::Ordering::SeqCst,
        );
        self.state.evidence_bound.store(
            observers.terminal_evidence.binding().is_some(),
            std::sync::atomic::Ordering::SeqCst,
        );
        Ok(Box::pin(tokio_stream::iter(vec![
            Ok(bridge_core::ports::Update::Text(format!(
                "VERDICT: {verdict}\nSUMMARY: review telemetry reached"
            ))),
            Ok(bridge_core::ports::Update::Done {
                stop_reason: "end_turn".into(),
                prefix_attestation: Default::default(),
            }),
        ])))
    }

    async fn cancel(&self, _session: &bridge_core::ids::SessionId) -> Result<(), BridgeError> {
        Ok(())
    }
}

struct ReviewTelemetryLease;
impl bridge_core::ports::Lease for ReviewTelemetryLease {}

struct ReviewTelemetryRegistry {
    backend: Arc<ReviewTelemetryBackend>,
}

#[async_trait::async_trait]
impl bridge_core::ports::AgentRegistry for ReviewTelemetryRegistry {
    async fn resolve(
        &self,
        id: &bridge_core::ids::AgentId,
    ) -> Result<bridge_core::ports::Resolved, BridgeError> {
        assert_eq!(id.as_str(), "codex");
        Ok(bridge_core::ports::Resolved {
            entry: Arc::new(acp_entry("codex")),
            backend: self.backend.clone(),
            lease: Box::new(ReviewTelemetryLease),
        })
    }

    fn default_id(&self) -> bridge_core::ids::AgentId {
        bridge_core::ids::AgentId::parse("codex").unwrap()
    }

    async fn apply(
        &self,
        _snapshot: bridge_core::domain::RegistrySnapshot,
    ) -> Result<(), BridgeError> {
        Ok(())
    }

    fn list(&self) -> Vec<bridge_core::ids::AgentId> {
        vec![self.default_id()]
    }
}

struct NoReviewSlice;

#[async_trait::async_trait]
impl slice::SliceRunner for NoReviewSlice {
    async fn produce(
        &self,
        _clone: &std::path::Path,
        _base: &str,
        _head: &str,
        _prism: &std::path::Path,
        _timeout: std::time::Duration,
    ) -> Result<Option<String>, String> {
        Ok(None)
    }
}

#[tokio::test]
async fn review_preparation_refuses_poisoned_config_before_sizing_slice_or_dispatch() {
    const TRACE_ENV: &str = "A2A_TEST_CLONE_REVIEW_REFUSAL_TRACE";
    let Some(trace) = std::env::var_os(TRACE_ENV).map(PathBuf::from) else {
        let dir = tempfile::tempdir().unwrap();
        let trace = dir.path().join("git-trace");
        let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "cli_tests::review_preparation_refuses_poisoned_config_before_sizing_slice_or_dispatch", "--nocapture"])
                .env(TRACE_ENV, &trace).env("GIT_TRACE", &trace).output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let commands = std::fs::read_to_string(trace).unwrap();
        let mut commands = commands
            .lines()
            .filter(|line| {
                line.contains("trace: built-in:")
                    || line.contains("trace: exec:")
                    || line.contains("trace: run_command:")
            })
            .peekable();
        assert!(commands.peek().is_some(), "no Git command trace recorded");
        for command in commands {
            assert!(
                command.contains("built-in: git config --no-includes --file"),
                "repository-aware Git must not run after refusal: {command}"
            );
        }
        return;
    };
    let (_root, _, clone, _) = custody_fixture();
    custody_git(&clone, &["config", "include.path", "secret-include"]);
    // Exclude fixture setup and exercise Apple Git's non-command trace output on every OS.
    std::fs::write(
        &trace,
        "exec-cmd.c:145  trace: resolved executable path from Darwin stack: /usr/bin/git\n",
    )
    .unwrap();
    let executor = bridge_workflow::executor::WorkflowExecutor::new(Arc::new(UnusedRegistry));
    let workflows = std::collections::HashMap::new();
    let review_cfg = Some(Ok(config::ReviewConfig {
        workflow: bridge_core::ids::WorkflowId::parse("review").unwrap(),
        max_output_bytes: 1024,
        timeout: Duration::from_secs(1),
        slice_cmd: "/never-run-prism".into(),
        slice_timeout: Duration::from_secs(1),
        slice_max_bytes: 1024,
        light_max_lines: 1,
        light_max_files: 1,
        thorough_min_lines: 100,
        thorough_min_files: 100,
        default_depth: review::Depth::Auto,
    }));
    let cwd = bridge_core::SessionCwd::parse(clone.to_str().unwrap()).unwrap();
    let (outcome, _) = run_review_step(
        &review_cfg,
        &workflows,
        &executor,
        "task",
        "HEAD^",
        "HEAD",
        &cwd,
        "test",
        1,
        &verify::VerifyOutcome::NotConfigured,
        review::Depth::Auto,
        &slice::ProdSliceRunner,
        ImplementAttemptTelemetry::new("refusal"),
        &Default::default(),
        &Default::default(),
    )
    .await;
    assert!(
        matches!(outcome, review::ReviewOutcome::Refused(ref e) if e.contains("include.path") && !e.contains("secret-include"))
    );
    assert!(matches!(
        tweak::classify(1, 3, &verify::VerifyOutcome::NotConfigured, &outcome),
        tweak::LoopStep::Stop(tweak::StopReason::StepError(_))
    ));
    assert!(matches!(
        implement_resume::load_checkpoint(&clone).unwrap().phase,
        implement_resume::ImplementPhase::FirstCommitCreated
    ));
    assert!(!clone
        .join(".git/a2a-bridge/review-slices/diff.patch")
        .exists());
    assert!(clone.exists());
}

#[tokio::test]
async fn r2f0b_implement_review_uses_attempt_owned_activity_and_terminal_evidence() {
    let state = Arc::new(ReviewTelemetryState::default());
    let executor =
        bridge_workflow::executor::WorkflowExecutor::new(Arc::new(ReviewTelemetryRegistry {
            backend: Arc::new(ReviewTelemetryBackend {
                state: state.clone(),
            }),
        }));
    let workflow_id = bridge_core::ids::WorkflowId::parse("implement-review").unwrap();
    let graph = Arc::new(bridge_workflow::graph::WorkflowGraph {
        id: workflow_id.clone(),
        nodes: vec![bridge_workflow::graph::WorkflowNode {
            model: None,
            effort: None,
            mode: None,
            id: bridge_core::ids::NodeId::parse("review").unwrap(),
            agent: bridge_core::ids::AgentId::parse("codex").unwrap(),
            prompt_template: "{{input}}".into(),
            inputs: vec![],
            retry: None,
            harvest_sanitization: None,
        }],
        panel: None,
        controls: None,
    });
    let workflows = std::collections::HashMap::from([(workflow_id.clone(), graph)]);
    let review_cfg = Some(Ok(config::ReviewConfig {
        workflow: workflow_id,
        max_output_bytes: 16 * 1024,
        timeout: std::time::Duration::from_secs(2),
        slice_cmd: "/unused/prism".into(),
        slice_timeout: std::time::Duration::from_millis(50),
        slice_max_bytes: 1024,
        light_max_lines: 1,
        light_max_files: 1,
        thorough_min_lines: 10,
        thorough_min_files: 10,
        default_depth: review::Depth::Forced(review::Tier::Standard),
    }));
    let directory = tempfile::tempdir().unwrap();
    let clone_cwd = bridge_core::SessionCwd::parse(&directory.path().to_string_lossy()).unwrap();
    custody_git(directory.path(), &["init", "-q"]);
    let telemetry = ImplementAttemptTelemetry::new("implement-review-attempt");

    let (outcome, _) = run_review_step(
        &review_cfg,
        &workflows,
        &executor,
        "review task",
        "base",
        "head",
        &clone_cwd,
        "review-task",
        1,
        &verify::VerifyOutcome::NotConfigured,
        review::Depth::Forced(review::Tier::Standard),
        &NoReviewSlice,
        telemetry.clone(),
        &bridge_controller::custody_push::CustodyConfig {
            review_history: false,
            ..Default::default()
        },
        &Default::default(),
    )
    .await;

    assert!(matches!(
        outcome,
        review::ReviewOutcome::Ran {
            verdict: review::Verdict::Approve,
            ..
        }
    ));
    assert!(
        state
            .activity_owned
            .load(std::sync::atomic::Ordering::SeqCst),
        "review activity must feed the implement attempt recorder"
    );
    assert!(
        state
            .evidence_bound
            .load(std::sync::atomic::Ordering::SeqCst),
        "review terminal evidence must carry an attempt-owned binding"
    );
    assert_eq!(telemetry.evidence().counts().reached, 1);
}

/// Registry stub for effects tests that never dispatch a workflow node.
struct UnusedRegistry;

#[async_trait::async_trait]
impl bridge_core::ports::AgentRegistry for UnusedRegistry {
    async fn resolve(
        &self,
        _id: &bridge_core::ids::AgentId,
    ) -> Result<bridge_core::ports::Resolved, BridgeError> {
        Err(BridgeError::UnknownAgent {
            id: "unused".into(),
        })
    }

    fn default_id(&self) -> bridge_core::ids::AgentId {
        bridge_core::ids::AgentId::parse("unused").expect("fixed id is valid")
    }

    async fn apply(
        &self,
        _snapshot: bridge_core::domain::RegistrySnapshot,
    ) -> Result<(), BridgeError> {
        Ok(())
    }

    fn list(&self) -> Vec<bridge_core::ids::AgentId> {
        Vec::new()
    }
}

/// Captures the classification each provider-turn advance receives through
/// the exact recorder the production fix path hands the turn runner.
struct ScopeProbeRunner {
    turns: Vec<Vec<u64>>,
    calls: std::sync::atomic::AtomicUsize,
    kinds: std::sync::Mutex<Vec<bridge_core::attempt_activity::ActivityKind>>,
}

#[async_trait::async_trait]
impl turn::TurnRunner for ScopeProbeRunner {
    async fn run_turn(
        &self,
        _session: &bridge_core::ids::SessionId,
        _parts: Vec<bridge_core::domain::Part>,
    ) -> bool {
        panic!("production implement turns must use run_turn_recorded")
    }

    async fn run_turn_recorded(
        &self,
        _session: &bridge_core::ids::SessionId,
        _parts: Vec<bridge_core::domain::Part>,
        _observer: Arc<dyn bridge_core::ports::DiagnosticObserver>,
        activity: Arc<dyn bridge_core::attempt_activity::AttemptRecorder>,
    ) -> bool {
        let index = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        for advance in &self.turns[index] {
            if let Some(observed) = activity.record(
                bridge_core::attempt_activity::AttemptPhase::Provider,
                bridge_core::attempt_activity::ActivityReason::MessageDelta,
                *advance,
            ) {
                self.kinds.lock().unwrap().push(observed.kind);
            }
        }
        true
    }
}

#[tokio::test]
async fn r2f0b_each_warm_fix_turn_gets_its_own_bounded_local_scope() {
    use bridge_core::attempt_activity::ActivityKind;
    use tweak::TweakEffects;

    let runner = ScopeProbeRunner {
        // Edit-shaped first turn emits cumulative advance 100; the later fix
        // turn resets its provider counters and emits 5 twice.
        turns: vec![vec![100], vec![5, 5]],
        calls: std::sync::atomic::AtomicUsize::new(0),
        kinds: std::sync::Mutex::new(Vec::new()),
    };
    let executor = bridge_workflow::executor::WorkflowExecutor::new(Arc::new(UnusedRegistry));
    let wf_map = std::collections::HashMap::new();
    let verify_cfg = None;
    let review_cfg = None;
    let directory = tempfile::tempdir().unwrap();
    let clone_cwd = bridge_core::SessionCwd::parse(&directory.path().to_string_lossy()).unwrap();
    let session = bridge_core::ids::SessionId::parse("implement-scope").unwrap();
    let telemetry = ImplementAttemptTelemetry::new("scope-task");
    let run = bridge_core::run_identity::RunHandle {
        instance_id: "run0".into(),
        host: "h".into(),
        lease: "/l/run0.lock".into(),
        start: "0".into(),
    };
    let mut effects = ProdEffects {
        verify_cfg: &verify_cfg,
        profile: None,
        custody_cfg: &bridge_controller::custody_push::CustodyConfig {
            push: false,
            ..Default::default()
        },
        evidence_cfg: &Default::default(),
        review_cfg: &review_cfg,
        wf_map: &wf_map,
        executor: &executor,
        runner: &runner,
        impl_session: &session,
        fix_template: Some("{{input}}".to_string()),
        clone_cwd: &clone_cwd,
        repo: directory.path(),
        task: "task",
        base_sha: "base",
        task_id: "scope-task",
        telemetry: telemetry.clone(),
        repository_ordinal: 0,
        last_head_sha: None,
        depth: review::Depth::Auto,
        run: &run,
        verify_owner: "owner9",
    };

    assert!(effects.fix(1, "first").await);
    assert!(effects.fix(2, "second").await);

    let kinds = runner.kinds.lock().unwrap().clone();
    assert_eq!(
        kinds.as_slice(),
        &[
            ActivityKind::MeaningfulProgress,
            ActivityKind::MeaningfulProgress,
            ActivityKind::Activity,
        ],
        "a later smaller real advance in a fresh provider turn is meaningful progress; \
             a duplicate within the same turn stays activity"
    );
    let tally = telemetry.recorder().tally().expect("attempt-global tally");
    assert!(!tally.overflowed);
    assert!(
        tally.max_advance >= 105,
        "the attempt tally accumulates across turns, got {}",
        tally.max_advance
    );
}

fn cr_entry(id: &str, mount: &str) -> AgentEntry {
    let mut e = acp_entry(id);
    e.kind = bridge_core::domain::AgentKind::ContainerRw;
    e.sandbox = Some(bridge_core::domain::SandboxConfig {
        runtime: None,
        image: "img".into(),
        mount: mount.into(),
        access: bridge_core::domain::MountAccess::Rw,
        egress: bridge_core::domain::EgressPolicy::Open,
        volumes: vec![],
    });
    e
}
fn snap(entries: Vec<AgentEntry>) -> bridge_core::domain::RegistrySnapshot {
    use bridge_core::ids::AgentId;
    bridge_core::domain::RegistrySnapshot {
        billing_identities: vec![],
        default: AgentId::parse("d").unwrap(),
        entries,
        allowed_cmds: vec![],
    }
}
fn wf(id: &str, agents: &[&str]) -> bridge_workflow::graph::WorkflowGraph {
    use bridge_core::ids::{AgentId, NodeId, WorkflowId};
    use bridge_workflow::graph::{WorkflowGraph, WorkflowNode};
    let nodes = agents
        .iter()
        .enumerate()
        .map(|(i, a)| WorkflowNode {
            model: None,
            effort: None,
            mode: None,
            id: NodeId::parse(format!("n{i}")).unwrap(),
            agent: AgentId::parse(*a).unwrap(),
            prompt_template: "{{input}}".into(),
            inputs: vec![],
            retry: None,
            harvest_sanitization: None,
        })
        .collect();
    WorkflowGraph {
        id: WorkflowId::parse(id).unwrap(),
        nodes,
        panel: None,
        controls: None,
    }
}

#[test]
fn resolve_impl_identity_happy_and_rejects() {
    let s = snap(vec![cr_entry("impl", "/root")]);
    let edit = wf("edit", &["impl"]);
    let fix = wf("fix", &["impl"]);
    // happy with + without fix
    assert_eq!(
        resolve_impl_identity(&edit, Some(&fix), &s)
            .unwrap()
            .id
            .as_str(),
        "impl"
    );
    assert!(resolve_impl_identity(&edit, None, &s).is_ok());
    // edit multi-node
    assert!(
        resolve_impl_identity(&wf("edit", &["impl", "impl"]), Some(&fix), &s)
            .unwrap_err()
            .contains("single-node")
    );
    // fix multi-node
    assert!(
        resolve_impl_identity(&edit, Some(&wf("fix", &["impl", "impl"])), &s)
            .unwrap_err()
            .contains("fix workflow must be single-node")
    );
    // fix agent != edit agent
    assert!(
        resolve_impl_identity(&edit, Some(&wf("fix", &["other"])), &s)
            .unwrap_err()
            .contains("must match the edit agent")
    );
    // impl absent from snapshot
    assert!(resolve_impl_identity(&edit, Some(&fix), &snap(vec![]))
        .unwrap_err()
        .contains("not found"));
    // impl present but not ContainerRw
    assert!(
        resolve_impl_identity(&edit, Some(&fix), &snap(vec![acp_entry("impl")]))
            .unwrap_err()
            .contains("container_rw")
    );
}

#[test]
fn rw_sweep_owner_matches_container_owner() {
    // spec §5 silent-leak guard: the recovery sweep owner MUST equal the warm backend's spawn-time
    // owner (both derive from container_owner over the SAME (config_path, mount, agent_id) triple).
    let cfg = std::path::Path::new("/cfg/a2a.toml");
    let s = snap(vec![cr_entry("impl", "/root")]);
    let targets = rw_sweep_targets(&s, cfg);
    assert_eq!(targets.len(), 1);
    assert_eq!(
        targets[0].1,
        container_owner(cfg, "/root", "impl"),
        "recovery-sweep owner must equal the backend spawn-time owner"
    );
}

// ---- F-1 review fix: the verify owner must be STABLE (repo-keyed), not clone-keyed --------------
//
// An earlier revision keyed the verify container's owner on the per-run quarantine clone path
// (`.a2a-implement/impl-<pid>-<nonce>`), which changes every run. `recover_orphans` is the SIGKILL-
// covering crash path: it runs at the START of the NEXT process (`RunEndGuard`, by contrast, is a
// same-process `Drop` guard that never fires under SIGKILL) and must RECOMPUTE the same owner a dead
// process's containers were labeled with, using only data that outlives that process. A clone-keyed
// owner can never be reproduced this way — the container leaks forever, unlike an impl `:rw`/`:ro`
// orphan in the same state, which recover_orphans DOES reach (its owner is keyed on the STATIC
// config-declared `sb.mount`, stable across runs).

#[test]
fn verify_owner_token_is_stable_across_runs_and_keyed_on_the_source_repo() {
    let cfg = std::path::Path::new("/cfg/a2a.toml");
    let repo = std::path::Path::new("/nonexistent/source/repo/for/test");

    // Two "runs" against the SAME source repo: verify_owner_token never sees a clone path at all, so
    // it must return the identical owner both times.
    let owner_run_a = verify_owner_token(cfg, repo);
    let owner_run_b = verify_owner_token(cfg, repo);
    assert_eq!(
        owner_run_a, owner_run_b,
        "the verify owner must be STABLE across runs of the same repo"
    );
    assert_eq!(
        owner_run_a,
        container_owner(cfg, &repo.to_string_lossy(), "verify"),
        "verify owner must equal container_owner over (config_path, SOURCE repo, \"verify\")"
    );
    // The bug this guards against: an owner derived from a per-run clone path would NOT match.
    let bogus_clone_derived = container_owner(cfg, "/root/.a2a-implement/impl-1234-abcd", "verify");
    assert_ne!(
        owner_run_a, bogus_clone_derived,
        "the verify owner must NOT be derived from any per-run clone path"
    );
}

#[test]
fn verify_sweep_target_is_none_when_verify_absent_or_invalid() {
    let cfg = std::path::Path::new("/cfg/a2a.toml");
    let repo = std::path::Path::new("/repo");
    assert!(verify_sweep_target(&None, cfg, repo).is_none());
    let err_cfg = Some(Err(config::ConfigError::Registry("x".into())));
    assert!(verify_sweep_target(&err_cfg, cfg, repo).is_none());
}

#[test]
fn verify_sweep_target_carries_the_configured_runtime_and_the_stable_owner() {
    let cfg = std::path::Path::new("/cfg/a2a.toml");
    let repo = std::path::Path::new("/repo");
    let vcfg = Some(Ok(verify::VerifyConfig {
        runtime: Some("podman".into()),
        image: "img".into(),
        cache: "c".into(),
        egress: bridge_core::domain::EgressPolicy::Open,
    }));
    let target = verify_sweep_target(&vcfg, cfg, repo).expect("verify configured");
    assert_eq!(target.0, "podman");
    assert_eq!(target.1, verify_owner_token(cfg, repo));
}

#[test]
fn recovery_owners_includes_the_verify_sweep_target() {
    // The direct claim under review: a verify container's owner appears in the SAME owner set
    // recover_orphans sweeps, alongside (not instead of) the existing :rw/:ro owners.
    let cfg = std::path::Path::new("/cfg/a2a.toml");
    let s = snap(vec![cr_entry("impl", "/root")]);
    let verify_owner = verify_owner_token(cfg, std::path::Path::new("/some/source/repo"));
    let owners = recovery_owners(&s, cfg, Some(("docker", verify_owner.as_str())));
    assert!(
        owners.contains(&("docker".to_string(), verify_owner.clone())),
        "the verify owner must be in the recovery sweep set: {owners:?}"
    );
    assert!(
        owners.contains(&("docker".to_string(), container_owner(cfg, "/root", "impl"))),
        "the existing :rw owner must still be swept: {owners:?}"
    );
}

#[test]
fn recovery_owners_omits_verify_when_not_configured() {
    let cfg = std::path::Path::new("/cfg/a2a.toml");
    let s = snap(vec![]);
    assert!(recovery_owners(&s, cfg, None).is_empty());
}

#[test]
fn acp_spawn_inputs_forwards_watchdog() {
    let mut entry = acp_entry("reader");
    entry.watchdog = Some(bridge_core::domain::WatchdogConfig {
        idle_timeout: std::time::Duration::from_secs(30),
        hard_wall_clock: std::time::Duration::from_secs(600),
    });
    let run = bridge_core::run_identity::RunHandle {
        instance_id: "run0".into(),
        host: "h".into(),
        lease: "/l/run0.lock".into(),
        start: "0".into(),
    };

    let (_, _, acp) = acp_spawn_inputs(
        &entry,
        std::path::PathBuf::from("/tmp"),
        std::path::Path::new("/cfg/a2a.toml"),
        &run,
    )
    .unwrap();

    let wd = acp.watchdog.as_ref().expect("watchdog is forwarded");
    assert_eq!(wd.idle_timeout, std::time::Duration::from_secs(30));
    assert_eq!(wd.hard_wall_clock, std::time::Duration::from_secs(600));
}

#[test]
fn sandboxed_acp_spawn_inputs_preserve_the_inner_adapter_command() {
    use bridge_core::domain::{EgressPolicy, MountAccess, SandboxConfig};

    let temp = tempfile::tempdir().unwrap();
    let mount = temp.path().to_string_lossy().into_owned();
    let runtime = std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let mut entry = acp_entry("opencode-reader");
    entry.cmd = Some("opencode".into());
    entry.sandbox = Some(SandboxConfig {
        runtime: Some(runtime.clone()),
        image: "img".into(),
        mount: mount.clone(),
        access: MountAccess::Ro,
        egress: EgressPolicy::Open,
        volumes: vec![],
    });
    let run = bridge_core::run_identity::RunHandle {
        instance_id: "run0".into(),
        host: "h".into(),
        lease: "/l/run0.lock".into(),
        start: "0".into(),
    };

    let (program, argv, acp) = acp_spawn_inputs(
        &entry,
        std::path::PathBuf::from(&mount),
        &temp.path().join("a2a.toml"),
        &run,
    )
    .unwrap();

    assert_eq!(program, runtime);
    assert_ne!(program, "opencode");
    assert!(argv.iter().any(|arg| arg == "opencode"));
    assert_eq!(acp.adapter_command.as_deref(), Some("opencode"));
}

#[test]
fn serving_configs_carry_the_entrys_rename_new_sessions() {
    use bridge_core::domain::{EgressPolicy, MountAccess, SandboxConfig};
    let run = bridge_core::run_identity::RunHandle {
        instance_id: "run0".into(),
        host: "h".into(),
        lease: "/l/run0.lock".into(),
        start: "0".into(),
    };
    let mut writer = acp_entry("writer");
    writer.cmd = Some("codex-acp".into());
    writer.kind = bridge_core::domain::AgentKind::ContainerRw;
    writer.sandbox = Some(SandboxConfig {
        runtime: None,
        image: "img".into(),
        mount: "/work".into(),
        access: MountAccess::Rw,
        egress: EgressPolicy::Open,
        volumes: vec![],
    });

    // Both ways a serving backend is configured from an entry: the ACP spawn inputs (host
    // and `:ro` agents) and the `:rw` container config. Off unless the entry asks for it.
    for rename_new_sessions in [false, true] {
        let mut reader = acp_entry("reader");
        // Absolute, so the test does not need `codex-acp` on PATH: a bare `codex-acp` goes
        // through the packaged wrapper, which resolves the binary on PATH.
        reader.cmd = Some("/opt/codex/bin/codex-acp".into());
        reader.rename_new_sessions = rename_new_sessions;
        let (_, _, acp) = acp_spawn_inputs(
            &reader,
            std::path::PathBuf::from("/tmp"),
            std::path::Path::new("/cfg/a2a.toml"),
            &run,
        )
        .unwrap();
        assert_eq!(acp.rename_new_sessions, rename_new_sessions);

        writer.rename_new_sessions = rename_new_sessions;
        let ccfg = container_rw_cfg_from_entry(&writer, &run).unwrap();
        assert_eq!(ccfg.rename_new_sessions, rename_new_sessions);
    }
}

#[test]
fn acp_spawn_inputs_threads_bridge_known_mcp_env_into_diagnostic_redactor() {
    const SECRET: &str = "bridge-known-mcp-secret";
    let mut entry = acp_entry("reader-redaction");
    entry.mcp = vec![bridge_core::mcp::McpServerSpec {
        name: "private-mcp".into(),
        command: "/bin/true".into(),
        args: vec![],
        env: vec![
            ("PRIVATE_TOKEN".into(), SECRET.into()),
            ("TEMPLATED_TOKEN".into(), "alpha{cwd}omega".into()),
        ],
    }];
    let run = bridge_core::run_identity::RunHandle {
        instance_id: "run-redaction".into(),
        host: "h".into(),
        lease: "/l/run-redaction.lock".into(),
        start: "0".into(),
    };

    let cwd = std::path::PathBuf::from("/tmp");
    let raw_cwd = cwd.to_string_lossy().into_owned();
    let effective_cwd = std::fs::canonicalize(&cwd)
        .unwrap_or(cwd.clone())
        .to_string_lossy()
        .into_owned();
    let (_, _, acp) =
        acp_spawn_inputs(&entry, cwd, std::path::Path::new("/cfg/a2a.toml"), &run).unwrap();
    let sanitized = acp
        .diagnostic_redactor
        .sanitize_stderr_line(&format!("adapter echoed {SECRET}"), 512);
    assert!(!sanitized.contains(SECRET));
    assert!(sanitized.contains("REDACTED KNOWN SECRET"));
    for expanded in [
        format!("alpha{raw_cwd}omega"),
        format!("alpha{effective_cwd}omega"),
    ] {
        let sanitized = acp
            .diagnostic_redactor
            .sanitize_stderr_line(&format!("adapter echoed {expanded}"), 512);
        assert!(
            !sanitized.contains(&expanded),
            "each value delivered after {{cwd}} substitution must be redacted"
        );
        assert!(sanitized.contains("REDACTED KNOWN SECRET"));
    }
}

#[test]
fn acp_spawn_inputs_removes_only_unique_secret_source_variables() {
    use bridge_core::mcp::{McpEnvValueSourceV1, McpServerSpec, SecretString};

    let secret = McpEnvValueSourceV1::SecretFromEnv {
        variable: "A2A_BRIDGE_TEST_SOURCE_SECRET".into(),
        resolved: SecretString::new("resolved-secret").unwrap(),
    };
    let mut entry = acp_entry("reader-secret-custody");
    entry.mcp = vec![
        McpServerSpec {
            name: "one".into(),
            command: "/bin/true".into(),
            args: vec![],
            env: vec![
                ("PUBLIC_DESTINATION".into(), "public".into()),
                ("SECRET_DESTINATION".into(), secret.clone()),
            ],
        },
        McpServerSpec {
            name: "two".into(),
            command: "/bin/true".into(),
            args: vec![],
            env: vec![("OTHER_DESTINATION".into(), secret)],
        },
    ];
    let run = bridge_core::run_identity::RunHandle {
        instance_id: "run-secret-custody".into(),
        host: "h".into(),
        lease: "/l/run-secret-custody.lock".into(),
        start: "0".into(),
    };

    let (_, _, acp) = acp_spawn_inputs(
        &entry,
        std::path::PathBuf::from("/tmp"),
        std::path::Path::new("/cfg/a2a.toml"),
        &run,
    )
    .unwrap();

    assert_eq!(acp.child_env_remove, vec!["A2A_BRIDGE_TEST_SOURCE_SECRET"]);
    assert!(!acp
        .child_env_remove
        .iter()
        .any(|name| { matches!(name.as_str(), "PUBLIC_DESTINATION" | "SECRET_DESTINATION") }));
}

#[cfg(unix)]
#[tokio::test]
async fn guarded_spawn_ignores_retargeted_static_cwd_for_native_mcp() {
    use bridge_core::mcp::{McpDelivery, McpServerSpec};
    use std::os::unix::fs::{symlink, PermissionsExt as _};

    let temp = tempfile::tempdir().unwrap();
    let owned_repo = temp.path().join("owned");
    std::fs::create_dir(&owned_repo).unwrap();
    let shared_alias = temp.path().join("source-link");
    symlink(&owned_repo, &shared_alias).unwrap();

    let snapshot =
        crate::local_file::snapshot_directory(&owned_repo, "guarded spawn test").unwrap();
    let pinned = crate::local_file::PinnedDirectory::open(
        &owned_repo,
        &snapshot.canonical_cwd,
        &snapshot.identity,
        "guarded spawn test",
    )
    .unwrap();
    let object_cwd = pinned.acp_session_cwd();
    let argv_log = temp.path().join("argv.log");
    let adapter = temp.path().join("codex-acp");
    std::fs::write(
        &adapter,
        format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > {argv_log:?}\nexit 99\n"),
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&adapter).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&adapter, permissions).unwrap();
    warm_up_script(&adapter);
    std::fs::remove_file(&argv_log).expect("the warm-up argv log");

    let mut entry = acp_entry("guarded-codex");
    entry.cmd = Some(adapter.to_string_lossy().into_owned());
    entry.session_cwd = Some(shared_alias.to_string_lossy().into_owned());
    entry.host_fallback_eligible = true;
    entry.mcp_delivery = McpDelivery::CodexNative;
    entry.mcp = vec![McpServerSpec {
        name: "prism".into(),
        command: "/opt/prism".into(),
        args: vec!["--repo".into(), "{cwd}".into()],
        env: vec![],
    }];

    // Model the review's post-authorization schedule: the source check already retained the exact
    // owned-repo descriptor, then the shared config alias was retargeted before lazy resolution.
    std::fs::remove_file(&shared_alias).unwrap();
    symlink(temp.path(), &shared_alias).unwrap();
    let broadened = std::fs::canonicalize(&shared_alias).unwrap();

    let policy: std::sync::Arc<dyn bridge_core::ports::PolicyEngine> =
        std::sync::Arc::new(AutoPolicy);
    let spawn = make_spawn_fn(
        policy,
        temp.path().join("a2a-bridge.toml"),
        bridge_core::run_identity::RunHandle {
            instance_id: "guarded-retarget".into(),
            host: "host".into(),
            lease: "/lease".into(),
            start: "0".into(),
        },
        None,
        1,
        None,
        Some(HostProcessCwd {
            pinned_directory: pinned.file_handle(),
            acp_session_cwd: object_cwd.clone(),
            retain_descriptor_after_exec: pinned.retain_descriptor_after_exec(),
        }),
    );
    let observer: std::sync::Arc<dyn bridge_core::ports::DiagnosticObserver> =
        std::sync::Arc::new(bridge_core::diagnostics::NoopDiagnosticObserver::default());
    // The fake adapter does not implement ACP; only its already-composed argv is under test.
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        spawn(std::sync::Arc::new(entry), None, observer),
    )
    .await;

    let argv = std::fs::read_to_string(&argv_log).expect("adapter must record composed argv");
    let object_cwd = object_cwd.to_string_lossy();
    assert!(
        argv.contains(object_cwd.as_ref()),
        "guarded MCP argv must use pinned object cwd {object_cwd:?}: {argv:?}"
    );
    assert!(
        !argv.contains(&broadened.to_string_lossy().into_owned()),
        "guarded MCP argv leaked retargeted static cwd {broadened:?}: {argv:?}"
    );
}

#[test]
fn acp_spawn_inputs_constructs_only_unique_typed_container_failures() {
    use bridge_core::diagnostics::{DiagnosticFailureClass, FailureDisposition};
    use bridge_core::domain::{EgressPolicy, MountAccess, SandboxConfig};

    let temp = tempfile::tempdir().unwrap();
    let mount = temp.path().join("repo");
    std::fs::create_dir(&mount).unwrap();
    let credential = temp.path().join("auth.json");
    std::fs::write(&credential, "{}").unwrap();
    let runtime = std::env::current_exe()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let healthy = SandboxConfig {
        runtime: Some(runtime),
        image: "reader:fixed".into(),
        mount: mount.to_string_lossy().into_owned(),
        access: MountAccess::Ro,
        egress: EgressPolicy::Open,
        volumes: vec![format!(
            "{}:/root/.codex/auth.json:ro",
            credential.display()
        )],
    };
    let run = bridge_core::run_identity::RunHandle {
        instance_id: "typed-container-preflight".into(),
        host: "host".into(),
        lease: "/lease".into(),
        start: "0".into(),
    };

    let mut healthy_entry = acp_entry("reader");
    healthy_entry.sandbox = Some(healthy.clone());
    assert!(
        acp_spawn_inputs(
            &healthy_entry,
            mount.clone(),
            temp.path().join("a2a-bridge.toml").as_path(),
            &run,
        )
        .is_ok(),
        "complete healthy typed evidence should permit composition"
    );

    let mut cases = Vec::new();
    let mut sandbox = healthy.clone();
    sandbox.runtime = Some(
        temp.path()
            .join("missing-runtime")
            .to_string_lossy()
            .into_owned(),
    );
    cases.push((DiagnosticFailureClass::ContainerRuntime, sandbox));
    let mut sandbox = healthy.clone();
    sandbox.image.clear();
    cases.push((DiagnosticFailureClass::ContainerImage, sandbox));
    let mut sandbox = healthy.clone();
    sandbox.egress = EgressPolicy::Locked {
        network: String::new(),
        proxy: "http://proxy.invalid".into(),
        no_proxy: None,
    };
    cases.push((DiagnosticFailureClass::ContainerNetwork, sandbox));
    let mut sandbox = healthy.clone();
    sandbox.mount = temp
        .path()
        .join("missing-mount")
        .to_string_lossy()
        .into_owned();
    cases.push((DiagnosticFailureClass::ContainerMount, sandbox));
    let mut sandbox = healthy.clone();
    sandbox.volumes = vec![format!(
        "{}:/root/.codex/auth.json:ro",
        temp.path().join("missing-auth.json").display()
    )];
    cases.push((DiagnosticFailureClass::ContainerCredentials, sandbox));

    for (expected, sandbox) in cases {
        let mut entry = acp_entry("reader");
        entry.sandbox = Some(sandbox);
        let error = match acp_spawn_inputs(
            &entry,
            mount.clone(),
            temp.path().join("a2a-bridge.toml").as_path(),
            &run,
        ) {
            Ok(_) => panic!("{expected:?} evidence unexpectedly composed"),
            Err(error) => error,
        };
        let BridgeError::AgentFailure { diagnostic } = error else {
            panic!("{expected:?} evidence returned an unstructured error");
        };
        assert_eq!(diagnostic.class(), expected);
        assert_eq!(
            diagnostic.disposition(),
            FailureDisposition::ContainerFallbackCandidate
        );
        assert!(!diagnostic.prompt_may_have_been_accepted());
    }

    let mut ambiguous = healthy;
    ambiguous.runtime = Some(
        temp.path()
            .join("missing-runtime")
            .to_string_lossy()
            .into_owned(),
    );
    ambiguous.image.clear();
    let mut entry = acp_entry("reader");
    entry.sandbox = Some(ambiguous);
    let error = match acp_spawn_inputs(
        &entry,
        mount,
        temp.path().join("a2a-bridge.toml").as_path(),
        &run,
    ) {
        Ok(_) => panic!("contradictory evidence unexpectedly composed"),
        Err(error) => error,
    };
    let BridgeError::AgentFailure { diagnostic } = error else {
        panic!("contradictory evidence returned an unstructured error");
    };
    assert_eq!(diagnostic.class(), DiagnosticFailureClass::Unknown);
    assert_eq!(diagnostic.disposition(), FailureDisposition::Fatal);
}

fn acp_entry(id: &str) -> AgentEntry {
    use bridge_core::ids::AgentId;
    use std::collections::BTreeMap;
    AgentEntry {
        id: AgentId::parse(id).unwrap(),
        cmd: Some("claude-agent-acp".into()),
        base_url: None,
        api_key_env: None,
        args: vec![],
        kind: bridge_core::domain::AgentKind::Acp,
        model_provider: None,
        model: None,
        effort: None,
        mode: None,
        preflight: false,
        fallback_models: vec![],
        cwd: None,
        session_cwd: None,
        sandbox: None,
        watchdog: None,
        liveness: None,
        mcp: vec![],
        mcp_delivery: Default::default(),
        auth_method: None,
        pre_authenticated: false,
        host_fallback_eligible: false,
        rename_new_sessions: false,
        name: None,
        description: None,
        tags: vec![],
        version: None,
        extensions: BTreeMap::new(),
    }
}

#[test]
fn acp_program_argv_raw_passthrough_and_sandbox_wrap() {
    use bridge_core::domain::{EgressPolicy, MountAccess, SandboxConfig};
    // raw: program = cmd, argv = args (Slice A compat).
    let raw = acp_entry("a");
    assert_eq!(
        acp_program_argv(&raw, None, &[], "/cwd").unwrap(),
        ("claude-agent-acp".to_string(), Vec::<String>::new())
    );
    // sandbox: program = runtime (docker), argv wraps the inner cli with the :ro mount.
    let mut sb = acp_entry("b");
    sb.sandbox = Some(SandboxConfig {
        runtime: None,
        image: "img".into(),
        mount: "/work".into(),
        access: MountAccess::Ro,
        egress: EgressPolicy::Open,
        volumes: vec![],
    });
    let (program, argv) = acp_program_argv(&sb, None, &[], "/cwd").unwrap();
    assert_eq!(program, "docker");
    assert_eq!(argv.last().unwrap(), "claude-agent-acp");
    assert!(argv.contains(&"/work:/work:ro".to_string()));
    // sandbox + a container name → the `--name` is spliced in (the :ro reaper path).
    let (_p, named) = acp_program_argv(&sb, Some("a2a-ro-owner-nonce"), &[], "/cwd").unwrap();
    assert!(named
        .windows(2)
        .any(|w| w == ["--name", "a2a-ro-owner-nonce"]));
    // missing cmd → ConfigInvalid.
    let mut nocmd = acp_entry("c");
    nocmd.cmd = None;
    assert!(acp_program_argv(&nocmd, None, &[], "/cwd").is_err());
}

#[test]
fn prefix_attestation_transport_classifies_wrapper_only_for_unsandboxed_bare_codex() {
    use bridge_core::domain::{EgressPolicy, MountAccess, SandboxConfig};

    let mut bare = acp_entry("codex");
    bare.cmd = Some("codex-acp".into());
    assert_eq!(
        acp_prefix_attestation_transport(&bare),
        bridge_acp::acp_backend::PrefixAttestationTransport::PackagedCodexAcpAttested
    );

    let mut sandboxed = bare.clone();
    sandboxed.sandbox = Some(SandboxConfig {
        runtime: None,
        image: "img".into(),
        mount: "/work".into(),
        access: MountAccess::Ro,
        egress: EgressPolicy::Open,
        volumes: vec![],
    });
    assert_eq!(
        acp_prefix_attestation_transport(&sandboxed),
        bridge_acp::acp_backend::PrefixAttestationTransport::Unsupported
    );

    let mut absolute = acp_entry("codex-absolute");
    absolute.cmd = Some("/usr/local/bin/codex-acp".into());
    assert_eq!(
        acp_prefix_attestation_transport(&absolute),
        bridge_acp::acp_backend::PrefixAttestationTransport::Unsupported
    );
}

#[test]
fn canonical_codex_child_requires_absolute_codex_acp_file() {
    let temp = tempfile::tempdir().unwrap();
    let child = temp
        .path()
        .join(format!("codex-acp{}", std::env::consts::EXE_SUFFIX));
    std::fs::write(&child, "#!/bin/sh\n").unwrap();
    assert_eq!(
        canonical_codex_acp_child(child.clone()).unwrap(),
        std::fs::canonicalize(&child)
            .unwrap()
            .to_string_lossy()
            .into_owned()
    );
    assert!(canonical_codex_acp_child(PathBuf::from("codex-acp")).is_err());
    assert!(canonical_codex_acp_child(temp.path().join("not-codex-acp")).is_err());
}

#[test]
fn acp_program_argv_appends_codex_native_mcp_args() {
    use bridge_core::domain::{EgressPolicy, MountAccess, SandboxConfig};
    use bridge_core::mcp::{McpDelivery, McpServerSpec};
    // A CodexNative-delivery agent gets `-c mcp_servers.*` args appended ({cwd}-substituted);
    // an Acp-delivery agent (claude) does NOT (it gets MCP via the session/new param).
    let mut codex = acp_entry("codex");
    codex.cmd = Some("codex-acp".into());
    codex.sandbox = Some(SandboxConfig {
        runtime: None,
        image: "img".into(),
        mount: "/work".into(),
        access: MountAccess::Ro,
        egress: EgressPolicy::Open,
        volumes: vec![],
    });
    codex.mcp_delivery = McpDelivery::CodexNative;
    codex.mcp = vec![McpServerSpec {
        name: "prism".into(),
        command: "/opt/prism".into(),
        args: vec!["--repo".into(), "{cwd}".into()],
        env: vec![],
    }];
    let (_p, argv) = acp_program_argv(&codex, None, &[], "/repo/z").unwrap();
    assert!(argv.iter().any(|a| a == "-c"), "argv has -c: {argv:?}");
    assert!(
        argv.iter()
            .any(|a| a == r#"mcp_servers.prism.command="/opt/prism""#),
        "command override present: {argv:?}"
    );
    assert!(
        argv.iter().any(|a| a.contains("/repo/z")) && !argv.iter().any(|a| a.contains("{cwd}")),
        "{{cwd}} substituted: {argv:?}"
    );
    // Acp delivery (claude) does NOT append -c args here.
    let mut claude = acp_entry("claude");
    claude.mcp_delivery = McpDelivery::Acp;
    claude.mcp = codex.mcp.clone();
    let (_p, argv) = acp_program_argv(&claude, None, &[], "/repo/z").unwrap();
    assert!(!argv.iter().any(|a| a == "-c"), "no -c for Acp: {argv:?}");
}

#[test]
fn bound_codex_argv_consumes_the_frozen_delivery_without_rerendering() {
    use bridge_core::execution_policy::{
        freeze_direct_checkout_v1, freeze_provider_attempt_v1, FrozenProviderLogicalSessionV1,
        PolicyNodeRefV1, ProviderFreezeInputV1,
    };
    use bridge_core::mcp::{McpDelivery, McpServerSpec};

    let mut codex = acp_entry("codex");
    codex.cmd = Some("/usr/bin/not-the-packaged-wrapper".into());
    codex.mcp_delivery = McpDelivery::CodexNative;
    codex.mcp = vec![McpServerSpec {
        name: "prism".into(),
        command: "/opt/prism".into(),
        args: vec!["--repo".into(), "{cwd}".into()],
        env: vec![],
    }];
    let bundle = freeze_provider_attempt_v1(&ProviderFreezeInputV1 {
        entry: &codex,
        overrides: None,
        node: PolicyNodeRefV1::from_node_id(0, "node"),
        logical_session: FrozenProviderLogicalSessionV1::Execute {
            candidate_ordinal: 0,
        },
        checkout: freeze_direct_checkout_v1(
            bridge_core::SessionCwd::parse("/persisted-worktree").unwrap(),
        ),
        provider_effect_key: None,
    })
    .unwrap();

    codex.mcp[0].args[1] = "/mutated-template".into();
    let (_program, argv) = acp_program_argv_bound(
        &codex,
        None,
        &[],
        "/wrong-late-cwd",
        Some(bundle.bound.delivery()),
    )
    .unwrap();
    assert!(argv.iter().any(|arg| arg.contains("/persisted-worktree")));
    assert!(!argv.iter().any(|arg| arg.contains("/wrong-late-cwd")));
    assert!(!argv.iter().any(|arg| arg.contains("/mutated-template")));
}

#[test]
fn acp_program_argv_wraps_unsandboxed_codex_and_preserves_mcp_args() {
    use bridge_core::mcp::{McpDelivery, McpServerSpec};
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = ENV_LOCK.lock().unwrap();

    let temp = tempfile::tempdir().unwrap();
    let child = temp
        .path()
        .join(format!("codex-acp{}", std::env::consts::EXE_SUFFIX));
    std::fs::write(&child, "#!/bin/sh\n").unwrap();
    let previous = std::env::var_os(CODEX_ACP_CHILD_ENV);
    std::env::set_var(CODEX_ACP_CHILD_ENV, &child);

    let mut codex = acp_entry("codex");
    codex.cmd = Some("codex-acp".into());
    codex.sandbox = None;
    codex.mcp_delivery = McpDelivery::CodexNative;
    codex.mcp = vec![McpServerSpec {
        name: "prism".into(),
        command: "/opt/prism".into(),
        args: vec!["--repo".into(), "{cwd}".into()],
        env: vec![],
    }];

    let result = acp_program_argv(&codex, None, &[], "/repo/z");
    match previous {
        Some(value) => std::env::set_var(CODEX_ACP_CHILD_ENV, value),
        None => std::env::remove_var(CODEX_ACP_CHILD_ENV),
    }

    let (program, argv) = result.unwrap();
    assert_eq!(program, packaged_codex_attested_wrapper().unwrap());
    assert_eq!(argv[0], CODEX_ACP_ATTESTED_INTERNAL_ARG);
    assert_eq!(argv[1], "--codex-acp");
    assert_eq!(
        argv[2],
        std::fs::canonicalize(&child)
            .unwrap()
            .to_string_lossy()
            .into_owned()
    );
    let separator = argv
        .iter()
        .position(|arg| arg == "--")
        .expect("wrapper separator");
    assert!(
        argv[separator + 1..].iter().any(|arg| arg == "-c"),
        "Codex-native MCP args must pass through the wrapper after --: {argv:?}"
    );
    assert!(
        argv[separator + 1..]
            .iter()
            .any(|arg| arg == r#"mcp_servers.prism.command="/opt/prism""#),
        "MCP command override missing after wrapper separator: {argv:?}"
    );
    assert!(
        argv[separator + 1..]
            .iter()
            .any(|arg| arg.contains("/repo/z")),
        "MCP cwd substitution missing after wrapper separator: {argv:?}"
    );
}

#[test]
fn flag_parses_value_and_missing() {
    let a = vec![
        "--url".to_string(),
        "http://x".to_string(),
        "code-review".to_string(),
    ];
    assert_eq!(flag(&a, "--url"), Some("http://x"));
    assert_eq!(flag(&a, "--nope"), None);
}

#[test]
fn resolve_static_session_cwd_chain() {
    assert_eq!(resolve_static_session_cwd(Some("/s"), Some("/c")), "/s"); // session_cwd wins
    assert_eq!(resolve_static_session_cwd(None, Some("/c")), "/c"); // falls to cwd
    assert_eq!(resolve_static_session_cwd(None, None), "."); // default
}

/// FU1 codex `{cwd}` CONTRACT TEST (Slice C1 D2 deterministic fork). The per-request `--session-cwd`
/// is stamped into `entry.session_cwd` (run-workflow ~L2081 / serve per-request) BEFORE the SpawnFn
/// runs. This LOCKS that the spawn-site resolution chain threads that stamped value through to codex's
/// native `-c mcp_servers.*` `{cwd}` substitution — NOT the bridge launch dir. Replays the EXACT chain
/// the spawn site runs: resolve_static_session_cwd → absolutize/passthrough → canonicalize-or-raw
/// (`acp_spawn_inputs`' `mcp_cwd`) → `acp_program_argv`. NOTE: deterministic source-level contract;
/// the live `{cwd}` gate (Phase B) is the final arbiter — the historical live break may be unreadable
/// from source, so a green here does NOT prove live behavior.
#[test]
fn codex_mcp_cwd_uses_stamped_session_cwd() {
    use bridge_core::mcp::{McpDelivery, McpServerSpec};
    // A real per-request Python repo dir so the spawn-site canonicalize() succeeds (mirrors prod).
    let repo = std::env::temp_dir().join(format!("a2a-fu1-pyrepo-{}", implement::nonce(8)));
    std::fs::create_dir_all(&repo).unwrap();
    let repo_str = repo.to_string_lossy().to_string();
    // canonicalize the expected value the same way `acp_spawn_inputs` computes `mcp_cwd` (on macOS
    // /tmp → /private/tmp), so the assertion matches what codex actually receives.
    let expected = std::fs::canonicalize(&repo)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| repo_str.clone());

    // A codex CodexNative agent whose mcp server args carry the `{cwd}` placeholder.
    let mut codex = acp_entry("codex");
    codex.cmd = Some("codex-acp".into());
    codex.sandbox = Some(bridge_core::domain::SandboxConfig {
        runtime: None,
        image: "img".into(),
        mount: "/work".into(),
        access: bridge_core::domain::MountAccess::Ro,
        egress: bridge_core::domain::EgressPolicy::Open,
        volumes: vec![],
    });
    codex.mcp_delivery = McpDelivery::CodexNative;
    codex.mcp = vec![McpServerSpec {
        name: "lsp".into(),
        command: "/opt/lsp-mcp".into(),
        args: vec![
            "--repo".into(),
            "{cwd}".into(),
            "--lang".into(),
            "auto".into(),
        ],
        env: vec![],
    }];
    // The per-request stamp the run-workflow/serve path applies BEFORE the SpawnFn runs.
    codex.session_cwd = Some(repo_str.clone());

    // Replay the EXACT spawn-site resolution chain (main.rs ~L470-471 → acp_spawn_inputs ~L201).
    let resolved = resolve_static_session_cwd(codex.session_cwd.as_deref(), codex.cwd.as_deref());
    let abs = {
        let p = PathBuf::from(&resolved);
        if p.is_absolute() {
            p
        } else {
            std::env::current_dir().unwrap().join(p)
        }
    };
    let mcp_cwd = std::fs::canonicalize(&abs)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| abs.to_string_lossy().into_owned());

    let (_p, argv) = acp_program_argv(&codex, None, &[], &mcp_cwd).unwrap();

    // The codex argv must carry the {cwd}-substituted STAMPED session_cwd (the python repo),
    // not the launch dir, and no literal {cwd} must survive.
    assert!(
        argv.iter().any(|a| a.contains(&expected)),
        "codex argv must contain stamped session_cwd {expected:?}: {argv:?}"
    );
    assert!(
        !argv.iter().any(|a| a.contains("{cwd}")),
        "no literal {{cwd}} may survive: {argv:?}"
    );
    let launch = std::env::current_dir()
        .unwrap()
        .to_string_lossy()
        .to_string();
    assert!(
        !argv.iter().any(|a| a.contains(&launch)),
        "codex argv must NOT contain the launch dir {launch:?}: {argv:?}"
    );

    std::fs::remove_dir_all(&repo).ok();
}

#[test]
fn serve_config_flag_parses_and_rejects_unknown() {
    assert_eq!(serve_config_flag(&[]).unwrap(), None);
    let a = vec!["--config".to_string(), "/x/a2a-bridge.toml".to_string()];
    assert_eq!(
        serve_config_flag(&a).unwrap(),
        Some(PathBuf::from("/x/a2a-bridge.toml"))
    );
    assert!(serve_config_flag(&["--config".to_string()]).is_err()); // missing value
    assert!(serve_config_flag(&["--bogus".to_string()]).is_err()); // unknown flag
}

#[test]
fn merge_usage_matches_the_actual_parser() {
    // `parse_merge_args` accepts these flags plus one positional <id>;
    // keep the usage constant honest against that, not a guess (W3-A).
    assert!(MERGE_USAGE.starts_with("usage: a2a-bridge merge <id>"));
    for flag in [
        "--config <path>",
        "--onto <branch>",
        "--integrate-current",
        "--force",
    ] {
        assert!(
            MERGE_USAGE.contains(flag),
            "missing {flag:?}: {MERGE_USAGE}"
        );
    }
}

#[test]
fn merge_parser_requires_explicit_current_integration_flag() {
    let exact = parse_merge_args(&["run-1".into(), "--onto".into(), "main".into()]).unwrap();
    assert_eq!(exact.mode, merge::MergeMode::ExactBase);
    assert_eq!(exact.onto.as_deref(), Some("main"));

    let parallel = parse_merge_args(&[
        "run-2".into(),
        "--config".into(),
        "parallel.toml".into(),
        "--onto".into(),
        "main".into(),
        "--integrate-current".into(),
    ])
    .unwrap();
    assert_eq!(parallel.id, "run-2");
    assert_eq!(parallel.config_path, PathBuf::from("parallel.toml"));
    assert_eq!(parallel.mode, merge::MergeMode::IntegrateCurrent);
    assert!(!parallel.force);

    assert!(parse_merge_args(&["run-3".into(), "--unknown".into()]).is_err());
}

// ---- W3-A: dispatcher-level `--help`/`-h` + silent-config-write removal ----

#[test]
fn dispatcher_help_covers_the_six_newly_helped_subcommands() {
    // Before wave 3 these six had NO `--help` handling at all (they'd fall straight into
    // their own arg parser, which either errors on the unknown `--help` token or — for
    // `init` — silently ignores it and scaffolds files). The dispatcher must now intercept
    // `--help`/`-h` as the FIRST post-subcommand arg for every one of them.
    let cases: &[(&str, &str)] = &[
        ("submit", SUBMIT_USAGE),
        ("task", TASK_USAGE),
        ("session", SESSION_USAGE),
        ("serve", SERVE_USAGE),
        ("merge", MERGE_USAGE),
        ("init", INIT_USAGE),
    ];
    for (word, expected) in cases {
        assert!(
            expected.starts_with(&format!("usage: a2a-bridge {word}")),
            "{word} usage constant must open with its own usage header: {expected:?}"
        );
        for help in ["--help", "-h"] {
            let args = vec!["a2a-bridge".to_string(), word.to_string(), help.to_string()];
            let sub = parse_top_subcommand(&args);
            assert_eq!(
                dispatcher_help(&sub, &args),
                Some(*expected),
                "{word} {help} should print its usage and exit 0"
            );
        }
    }
}

#[test]
fn dispatcher_help_covers_doctor() {
    // W3-B: `doctor --help`/`-h` must be intercepted before `doctor_cmd`'s own parsing runs —
    // exactly the same contract as the six W3-A subcommands above (see that test + the
    // `dispatcher_help` doc comment for why `doctor` is listed even though its own parser
    // also checks `--help` defensively).
    assert!(DOCTOR_USAGE.starts_with("usage: a2a-bridge doctor"));
    for help in ["--help", "-h"] {
        let args = vec![
            "a2a-bridge".to_string(),
            "doctor".to_string(),
            help.to_string(),
        ];
        let sub = parse_top_subcommand(&args);
        assert_eq!(
            dispatcher_help(&sub, &args),
            Some(DOCTOR_USAGE),
            "doctor {help} should print its usage and exit 0"
        );
    }
}

#[test]
fn dispatcher_help_covers_smoke_before_the_billing_barrier() {
    assert!(SMOKE_USAGE.starts_with("usage: a2a-bridge smoke"));
    for help in ["--help", "-h"] {
        let args = vec![
            "a2a-bridge".to_string(),
            "smoke".to_string(),
            help.to_string(),
        ];
        let sub = parse_top_subcommand(&args);
        assert_eq!(sub, TopSubcommand::Smoke);
        assert_eq!(dispatcher_help(&sub, &args), Some(SMOKE_USAGE));
    }
}

#[test]
fn dispatcher_help_covers_compatibility_before_the_billing_barrier() {
    assert!(compatibility::USAGE.starts_with("usage: a2a-bridge compatibility"));
    for help in ["--help", "-h"] {
        let args = vec![
            "a2a-bridge".to_string(),
            "compatibility".to_string(),
            help.to_string(),
        ];
        let sub = parse_top_subcommand(&args);
        assert_eq!(sub, TopSubcommand::Compatibility);
        assert_eq!(dispatcher_help(&sub, &args), Some(compatibility::USAGE));
    }
}

#[test]
fn dispatcher_help_covers_fallback_plan_before_any_file_read() {
    assert!(fallback_plan::USAGE.starts_with("usage: a2a-bridge fallback-plan"));
    for help in ["--help", "-h"] {
        let args = vec![
            "a2a-bridge".to_string(),
            "fallback-plan".to_string(),
            help.to_string(),
        ];
        let sub = parse_top_subcommand(&args);
        assert_eq!(sub, TopSubcommand::FallbackPlan);
        assert_eq!(dispatcher_help(&sub, &args), Some(fallback_plan::USAGE));
    }
}

#[test]
fn dispatcher_help_does_not_fire_outside_its_narrow_contract() {
    // Not the first post-subcommand arg (nested forms are out of scope this wave).
    let nested = vec![
        "a2a-bridge".to_string(),
        "task".to_string(),
        "get".to_string(),
        "--help".to_string(),
    ];
    assert_eq!(
        dispatcher_help(&parse_top_subcommand(&nested), &nested),
        None
    );
    // A normal (non-help) invocation of a newly-helped subcommand must pass through
    // untouched, so real usage still reaches the subcommand's own handler.
    let normal = vec![
        "a2a-bridge".to_string(),
        "init".to_string(),
        "--agents".to_string(),
        "kiro".to_string(),
    ];
    assert_eq!(
        dispatcher_help(&parse_top_subcommand(&normal), &normal),
        None
    );
    // A subcommand that already handles its own `--help` (e.g. `mcp`) is NOT in the
    // dispatcher's map — it must stay None so `mcp_cmd`'s own check (still) prints
    // MCP_USAGE.
    let mcp = vec![
        "a2a-bridge".to_string(),
        "mcp".to_string(),
        "--help".to_string(),
    ];
    assert_eq!(dispatcher_help(&parse_top_subcommand(&mcp), &mcp), None);
    // Bare invocation (no subcommand at all) has nothing at index 2 to check.
    let bare = vec!["a2a-bridge".to_string()];
    assert_eq!(dispatcher_help(&parse_top_subcommand(&bare), &bare), None);
}

#[test]
fn dispatcher_help_intercepts_init_before_any_scaffold() {
    // The dangerous case (verified in the spec): `init`'s permissive `flag()` helper
    // ignores unknown flags, so `init --help` used to fall through into `init_cmd` and
    // scaffold a full config + prompts. Mirror main()'s real prelude — parse the
    // subcommand, then check `dispatcher_help` BEFORE ever calling `init_cmd` — and prove
    // the `--dir` target (present in argv, exactly as a real invocation would have it) is
    // never touched.
    let dir = tempfile::tempdir().unwrap();
    let args = vec![
        "a2a-bridge".to_string(),
        "init".to_string(),
        "--help".to_string(),
        "--dir".to_string(),
        dir.path().to_string_lossy().to_string(),
    ];
    let sub = parse_top_subcommand(&args);
    let usage = dispatcher_help(&sub, &args)
        .expect("dispatcher must intercept `init --help` before init_cmd's parser runs");
    assert!(usage.starts_with("usage: a2a-bridge init"));
    assert_eq!(
        std::fs::read_dir(dir.path()).unwrap().count(),
        0,
        "init --help must not scaffold any files"
    );
}

#[test]
fn require_config_path_none_matches_the_bare_serve_and_mcp_default() {
    // No explicit --config: bare `a2a-bridge`/`serve` and `mcp` with no --config both
    // resolve the same relative CONFIG_PATH ("a2a-bridge.toml") against the process cwd.
    // Cargo runs this crate's unit tests with cwd == the package dir (bin/a2a-bridge/),
    // which has no such file, so this exercises the real "no --config, no file present"
    // path without mutating the process cwd (unsafe to do under parallel test threads).
    let err = require_config_path(None).unwrap_err().to_string();
    assert!(err.contains("a2a-bridge.toml"), "{err}");
    assert!(err.contains("run `a2a-bridge init`"), "{err}");
}

#[test]
fn require_config_path_missing_explicit_errors_with_init_hint_and_writes_nothing() {
    // Represents `serve --config <path>` / `mcp --config <path>` pointed at a config that
    // doesn't exist yet. Wave 3 removed the silent DEFAULT_CONFIG auto-write both callers
    // used to do here — it must now hard-error with the `init` hint and touch NOTHING.
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("a2a-bridge.toml");
    let err = require_config_path(Some(missing.clone()))
        .unwrap_err()
        .to_string();
    assert!(err.contains("run `a2a-bridge init`"), "{err}");
    assert!(
        !missing.exists(),
        "must never write the config it was asked for"
    );
    assert_eq!(
        std::fs::read_dir(dir.path()).unwrap().count(),
        0,
        "must create no files at all in the config's directory"
    );

    // An existing config still resolves Ok, unchanged (init remains the only writer).
    std::fs::write(&missing, "default = \"kiro\"\n").unwrap();
    assert_eq!(require_config_path(Some(missing.clone())).unwrap(), missing);
}

#[tokio::test]
async fn mcp_cmd_missing_explicit_config_errors_with_init_hint_and_creates_no_file() {
    // End-to-end through the real `mcp_cmd` entry point (not just the shared helper):
    // proves the wiring, not only the helper in isolation.
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("a2a-bridge.toml");
    let err = mcp_cmd(&["--config".to_string(), cfg.to_string_lossy().to_string()])
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("run `a2a-bridge init`"), "{err}");
    assert_eq!(
        std::fs::read_dir(dir.path()).unwrap().count(),
        0,
        "mcp must not scaffold a2a-bridge.toml on a missing config (init is the only writer)"
    );
}

#[test]
fn init_default_resolution_and_allowed_cmds() {
    // kiro present -> default kiro; allowed_cmds = the ACP cmds (api excluded).
    let all = vec![
        "kiro".to_string(),
        "codex".to_string(),
        "claude".to_string(),
        "api".to_string(),
    ];
    let cfg = build_init_config(&all, None).unwrap();
    assert!(cfg.contains("default = \"kiro\""));
    assert!(cfg.contains(r#"allowed_cmds = ["kiro-cli", "codex-acp", "claude-agent-acp"]"#));
    // kiro excluded -> default falls to the first selected agent (codex), not a dangling kiro.
    let codex_only = vec!["codex".to_string()];
    let cfg = build_init_config(&codex_only, None).unwrap();
    assert!(cfg.contains("default = \"codex\""));
    assert!(cfg.contains("pre_authenticated = true"));
    // --default override must be among the selected agents.
    assert!(build_init_config(&codex_only, Some("claude")).is_err());
    assert!(build_init_config(&codex_only, Some("codex")).is_ok());
}

#[test]
fn init_workflows_only_when_codex_and_claude_present() {
    // Both -> the review workflows are emitted.
    let both = vec!["codex".to_string(), "claude".to_string()];
    assert!(build_init_config(&both, None)
        .unwrap()
        .contains("[[workflows]]"));
    // Missing one -> NO workflows (else load_workflows fails on a missing agent).
    let codex_only = vec!["codex".to_string()];
    assert!(!build_init_config(&codex_only, None)
        .unwrap()
        .contains("[[workflows]]"));
}

#[test]
fn init_antigravity_uses_native_acp_and_cached_login_only_when_selected() {
    for selection in [Some("antigravity"), Some("antigravity,kiro"), None] {
        let dir = tempfile::tempdir().unwrap();
        let mut args = vec!["--dir".into(), dir.path().display().to_string()];
        if let Some(ids) = selection {
            args.extend(["--agents".into(), ids.into()]);
        }
        init_cmd(&args).unwrap();
        let raw = std::fs::read_to_string(dir.path().join("a2a-bridge.toml")).unwrap();
        let snap = config::RegistryConfig::parse(&raw)
            .unwrap()
            .into_snapshot()
            .unwrap();
        let entry = snap.entries.iter().find(|e| e.id.as_str() == "antigravity");
        assert_eq!(
            snap.allowed_cmds.iter().any(|c| c == "agy"),
            selection.is_some()
        );
        assert_eq!(entry.is_some(), selection.is_some());
        if let Some(entry) = entry {
            assert_eq!(entry.cmd.as_deref(), Some("agy"));
            assert_eq!(entry.args, ["acp"]);
            assert!(entry.pre_authenticated && entry.auth_method.is_none());
            assert!(entry.model.is_none() && entry.mode.is_none() && entry.effort.is_none());
        }
        let default = if selection == Some("antigravity") {
            "antigravity"
        } else {
            "kiro"
        };
        assert!(raw.contains(&format!("default = {default:?}")));
    }
}

#[test]
fn init_generated_config_parses_and_loads() {
    // End-to-end: init writes config + prompts; the generated config parses AND
    // its workflows load (prompt paths resolve relative to the config dir).
    let dir = std::env::temp_dir().join(format!("a2a-init-test-gen-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    init_cmd(&[
        "--dir".to_string(),
        dir.to_string_lossy().to_string(),
        "--agents".to_string(),
        "kiro,codex,claude".to_string(),
    ])
    .unwrap();
    let raw = std::fs::read_to_string(dir.join("a2a-bridge.toml")).unwrap();
    let cfg = config::RegistryConfig::parse(&raw).unwrap();
    // The scaffold documents the idle-adapter knob under [server]; uncommented, it parses.
    let enabled = raw.replace("# adapter_idle_ttl_secs", "adapter_idle_ttl_secs");
    assert_ne!(enabled, raw, "scaffold documents adapter_idle_ttl_secs");
    assert_eq!(
        config::RegistryConfig::parse(&enabled)
            .unwrap()
            .server
            .adapter_idle_ttl_secs,
        300
    );
    let wf = cfg.load_workflows(&dir).unwrap();
    assert_eq!(
        wf.len(),
        5,
        "code-review + implement-review + spec-review + plan-review + design load"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn podman_example_parses_validates_and_mirrors_docker() {
    // The shipped podman example must parse, snapshot, satisfy the S3 runtime allowlist, and
    // differ from the docker example ONLY on the runtime/allowlist axes (no structural drift).
    let podman_src = include_str!("../../../examples/a2a-bridge.containerized.podman.toml");
    let docker_src = include_str!("../../../examples/a2a-bridge.containerized.toml");

    let cfg = config::RegistryConfig::parse(podman_src).expect("podman example parses");
    let snap = cfg.into_snapshot().expect("podman example snapshots");
    // S3 precondition (what Registry::new validates at boot): every sandbox runtime is allowlisted.
    assert!(
        snap.allowed_cmds.iter().any(|c| c == "podman"),
        "allowed_cmds must list podman"
    );
    for e in &snap.entries {
        if let Some(sb) = &e.sandbox {
            assert!(
                snap.allowed_cmds.iter().any(|c| c == sb.runtime()),
                "S3: sandbox runtime {:?} must be allowlisted",
                sb.runtime()
            );
            assert_eq!(
                sb.runtime(),
                "podman",
                "every sandbox uses the podman runtime"
            );
        }
    }

    // Parity (structural, ordered): strip the ONLY permitted differences — full-line comments, the
    // `runtime = …` lines, and the `allowed_cmds = …` line — and the remainders must be byte-identical.
    // This catches drift a line-SET diff misses: e.g. flipping a reader to `access = "rw"` changes a
    // structural line (an exact-remainder mismatch) even though `access = "rw"` exists elsewhere.
    let structural = |s: &str| -> Vec<String> {
        s.lines()
            .map(str::trim_end)
            .filter(|l| {
                let t = l.trim();
                !t.starts_with('#')
                    && !t.starts_with("runtime =")
                    && !t.starts_with("allowed_cmds =")
            })
            .map(String::from)
            .collect()
    };
    assert_eq!(
        structural(podman_src),
        structural(docker_src),
        "podman example must equal the docker example modulo comments + runtime/allowed_cmds lines"
    );
}

#[test]
fn preflight_reports_unresponsive_runtimes_and_skips_empty() {
    use std::collections::BTreeSet;
    // Host-only config (no sandboxed runtimes) → nothing to report.
    assert!(missing_runtimes(&BTreeSet::new(), &|_| true).is_empty());
    let mut s = BTreeSet::new();
    s.insert("podman".to_string());
    // Probe fails → reported (the caller warns).
    assert_eq!(missing_runtimes(&s, &|_| false), vec!["podman".to_string()]);
    // Probe succeeds → not reported.
    assert!(missing_runtimes(&s, &|_| true).is_empty());
}

#[test]
fn preflight_only_probes_allowlisted_runtimes() {
    // SECURITY (review BLOCKER): a sandbox runtime NOT in allowed_cmds must never reach the probe —
    // probing would execute a config-named binary outside the allowlist. into_snapshot doesn't enforce
    // S3 (Registry::new does), so such a config can reach preflight; runtimes_to_probe must drop it.
    let toml = r#"
default = "a"
allowed_cwd_root = "/tmp"
[server]
addr = "127.0.0.1:8080"
[registry]
allowed_cmds = ["podman"]
[[agents]]
id = "a"
cmd = "codex-acp"
[agents.sandbox]
runtime = "/tmp/evil-binary"
image = "img"
mount = "/tmp"
access = "ro"
egress = "open"
"#;
    let snap = config::RegistryConfig::parse(toml)
        .unwrap()
        .into_snapshot()
        .unwrap();
    let probe = runtimes_to_probe(&snap, None);
    assert!(
        !probe.iter().any(|r| r.contains("evil")),
        "un-allowlisted runtime must NOT be probed: {probe:?}"
    );
    assert!(probe.is_empty(), "only allowlisted runtimes are probed");
}

#[test]
fn verify_runtime_gate_rejects_via_snapshot_allowlist() {
    // [registry]-less all-podman config: into_snapshot's default union is {podman} (the sandbox
    // runtime), so a defaulted-docker [verify] is rejected by the gate → VerifyOutcome::ConfigError
    // (no container spawns). Proves the snapshot -> gate -> run_verify_step wiring, runtime-free.
    let toml = r#"
default = "a"
allowed_cwd_root = "/tmp"
[server]
addr = "127.0.0.1:8080"
[[agents]]
id = "a"
cmd = "codex-acp"
[agents.sandbox]
runtime = "podman"
image = "img"
mount = "/tmp"
access = "ro"
egress = "open"
[verify]
image = "img"
cache = "c"
egress = "open"
[[languages]]
id = "rust"
fetch = "cargo fetch --locked"
warm_cache = "a2a-impl-lsp-cache"
dep_cache_path = "/cargo"
verify_cache_path = "/cache"
[[languages.verify]]
name = "t"
cmd = "true"
"#;
    let cfg = config::RegistryConfig::parse(toml).expect("parses");
    let verify_cfg = cfg.verify.as_ref().map(|t| t.to_config());
    let profile = select_profile(
        &cfg,
        &LangArg::Explicit("rust".into()),
        std::path::Path::new("/"),
    )
    .expect("profile");
    let snapshot = cfg.into_snapshot().expect("snapshots");
    assert!(
        snapshot.allowed_cmds.iter().any(|c| c == "podman")
            && !snapshot.allowed_cmds.iter().any(|c| c == "docker"),
        "default union is podman-only"
    );
    let gated = config::gate_verify_runtime(verify_cfg, &snapshot.allowed_cmds);
    let run = bridge_core::run_identity::RunHandle {
        instance_id: "run0".into(),
        host: "h".into(),
        lease: "/l/run0.lock".into(),
        start: "0".into(),
    };
    let outcome = run_verify_step(
        &gated,
        profile.as_ref(),
        &bridge_core::SessionCwd::parse("/tmp").unwrap(),
        std::path::Path::new("/tmp"),
        &bridge_core::attempt_activity::NoopAttemptRecorder,
        &run,
        "owner9",
    );
    assert!(
        matches!(outcome, verify::VerifyOutcome::ConfigError),
        "defaulted-docker verify under an all-podman allowlist → ConfigError"
    );
}

#[test]
fn init_scaffold_resolves_named_prompts() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path().to_str().unwrap();
    init_cmd(&[
        "--dir".into(),
        d.into(),
        "--agents".into(),
        "codex,claude".into(),
    ])
    .unwrap();
    let cfg = dir.path().join("a2a-bridge.toml");
    let lines = prompt_list_lines(&cfg).unwrap();
    assert!(
        !lines.is_empty(),
        "init should scaffold at least one named prompt"
    );
    let raw = std::fs::read_to_string(&cfg).unwrap();
    assert!(raw.contains("[[prompts]]") && raw.contains("prompt = \""));
    let workflows = toml::from_str::<config::RegistryConfig>(&raw)
        .unwrap()
        .load_workflows(dir.path())
        .unwrap();
    let workflow_id = bridge_core::ids::WorkflowId::parse("code-review").unwrap();
    let node_id = bridge_core::ids::NodeId::parse("review").unwrap();
    let node = workflows
        .get(&workflow_id)
        .unwrap()
        .nodes
        .iter()
        .find(|candidate| candidate.id == node_id)
        .unwrap();
    assert_eq!(
        node.prompt_template,
        include_str!("../../../prompts/review-sol-risk.md")
    );
    assert_eq!(node.agent.as_str(), "codex");
    assert_eq!(workflows.get(&workflow_id).unwrap().nodes.len(), 1);
    assert!(raw.contains("model = \"gpt-5.6-sol\""));
    assert!(raw.contains("effort = \"xhigh\""));
    assert!(raw.contains("mode = \"read-only\""));
}

#[test]
fn init_clobber_guard_and_force_and_unknown_agent() {
    let dir = std::env::temp_dir().join(format!("a2a-init-test-force-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let args = |extra: &[&str]| {
        let mut v = vec!["--dir".to_string(), dir.to_string_lossy().to_string()];
        v.extend(extra.iter().map(|s| s.to_string()));
        v
    };
    // First init succeeds.
    init_cmd(&args(&["--agents", "kiro"])).unwrap();
    // Second init REFUSES (would clobber the managed files).
    assert!(init_cmd(&args(&["--agents", "kiro"])).is_err());
    // ...but --force overwrites the managed set.
    init_cmd(&args(&["--agents", "kiro", "--force"])).unwrap();
    // An unknown agent name errors BEFORE writing anything.
    let bad = std::env::temp_dir().join(format!("a2a-init-test-bad-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&bad);
    assert!(init_cmd(&[
        "--dir".to_string(),
        bad.to_string_lossy().to_string(),
        "--agents".to_string(),
        "kiro,bogus".to_string(),
    ])
    .is_err());
    assert!(
        !bad.join("a2a-bridge.toml").exists(),
        "no files written on bad --agents"
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&bad);
}

#[test]
fn reference_multi_agent_config_parses_and_loads() {
    // The committed examples/ config parses + its workflows load via ../prompts/.
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/a2a-bridge.multi-agent.toml");
    let raw = std::fs::read_to_string(&path).unwrap();
    let cfg = config::RegistryConfig::parse(&raw).unwrap();
    let base = path.parent().unwrap();
    let wf = cfg.load_workflows(base).unwrap();
    assert_eq!(wf.len(), 4);
}

#[test]
fn reference_containerized_config_parses_and_loads() {
    // The config `implement` uses — parses, snapshot-validates (kind-aware), and its workflows load.
    // Also pins the codex impl default (effort=high) so a bad edit to that agent fails loud here.
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/a2a-bridge.containerized.toml");
    let raw = std::fs::read_to_string(&path).unwrap();
    let cfg = config::RegistryConfig::parse(&raw).unwrap();
    let base = path.parent().unwrap();
    let wf = cfg.load_workflows(base).unwrap();
    // The named workflows agents reach for are present (count is incidental).
    for id in ["design", "code-review", "implement-edit", "implement-fix"] {
        assert!(
            wf.keys().any(|k| k.as_str() == id),
            "workflow {id:?} missing"
        );
    }
    let snap = cfg.into_snapshot().unwrap();
    let impl_agent = snap
        .entries
        .iter()
        .find(|e| e.id.as_str() == "impl")
        .expect("impl agent present");
    assert_eq!(impl_agent.cmd.as_deref(), Some("codex-acp"));
    assert_eq!(impl_agent.effort, Some(bridge_core::domain::Effort::High));
    assert_eq!(impl_agent.kind, bridge_core::domain::AgentKind::ContainerRw);
}

#[test]
fn manifest_parse_defaults_id_dedups_and_xor_input() {
    let base = std::path::Path::new(".");
    let items = super::parse_batch_manifest(
        r#"
[[item]]
input = "one"
"#,
        base,
    )
    .unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].item_id, "0");
    assert_eq!(items[0].input, "one");

    assert!(super::parse_batch_manifest(
        r#"
[[item]]
id = "same"
input = "one"

[[item]]
id = "same"
input = "two"
"#,
        base,
    )
    .is_err());

    assert!(super::parse_batch_manifest(
        r#"
[[item]]
input = "one"
input_file = "one.md"
"#,
        base,
    )
    .is_err());

    assert!(super::parse_batch_manifest(
        r#"
[[item]]
id = "empty"
"#,
        base,
    )
    .is_err());

    assert!(super::parse_batch_manifest("", base).is_err());
}

#[test]
fn task_spec_subcommand_is_registered() {
    let raw_args: Vec<String> = ["a2a-bridge", "task-spec", "schema"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    assert_eq!(
        super::parse_top_subcommand(&raw_args),
        super::TopSubcommand::TaskSpec
    );

    assert!(super::task_spec_cmd(&["schema".to_string()]).is_ok());
    assert!(super::task_spec_cmd(&["template".to_string(), "implement".to_string()]).is_ok());

    let path = temp_task_spec_path("task-spec-registered");
    std::fs::write(&path, valid_implement_task_spec()).unwrap();
    assert!(
        super::task_spec_cmd(&["input".to_string(), path.to_string_lossy().to_string(),]).is_ok()
    );
    let _ = std::fs::remove_file(&path);

    assert!(super::task_spec_cmd(&["bogus".to_string()]).is_err());
}

#[test]
fn validate_subcommand_is_registered_and_validates_reference_configs() {
    let raw_args: Vec<String> = ["a2a-bridge", "validate", "--config", "x"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    assert_eq!(
        super::parse_top_subcommand(&raw_args),
        super::TopSubcommand::Validate
    );

    let root = super::repo_root();
    for rel in [
        "examples/a2a-bridge.multi-agent.toml",
        "examples/a2a-bridge.containerized.toml",
        "examples/a2a-bridge.containerized.podman.toml",
        "examples/a2a-bridge.workflows.toml",
        "examples/a2a-bridge.panel.toml",
    ] {
        let report = super::validate_config_file(
            &root.join(rel),
            super::ExamplesPolicy::Off,
            &[],
            super::ValidationScope::Full,
        )
        .unwrap();
        assert!(
            report.workflow_count > 0,
            "{rel} should load at least one workflow"
        );
    }
}

fn validate_repo_hygiene_args(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| arg.to_string()).collect()
}

fn validate_repo_hygiene_git(repo: &std::path::Path, args: &[&str]) {
    assert!(
        std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .status()
            .unwrap()
            .success(),
        "git {args:?} should succeed"
    );
}

fn validate_repo_hygiene_temp_repo() -> (tempfile::TempDir, std::path::PathBuf) {
    let td = tempfile::tempdir().unwrap();
    let repo = td.path().to_path_buf();
    validate_repo_hygiene_git(&repo, &["init", "-q", "-b", "main"]);
    validate_repo_hygiene_git(&repo, &["config", "user.name", "t"]);
    validate_repo_hygiene_git(&repo, &["config", "user.email", "t@t"]);
    std::fs::write(repo.join("README.md"), "hi\n").unwrap();
    validate_repo_hygiene_git(&repo, &["add", "README.md"]);
    validate_repo_hygiene_git(&repo, &["commit", "-q", "-m", "init"]);
    (td, repo)
}

fn validate_repo_hygiene_write(repo: &std::path::Path, rel: &str, contents: &str) {
    let path = repo.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, contents).unwrap();
}

fn validate_repo_hygiene_write_allowlist(repo: &std::path::Path, entries: &[&str]) {
    let mut raw = entries.join("\n");
    if !raw.is_empty() {
        raw.push('\n');
    }
    validate_repo_hygiene_write(repo, DEFAULT_ARTIFACT_ALLOWLIST_PATH, &raw);
    validate_repo_hygiene_stage(repo, &[DEFAULT_ARTIFACT_ALLOWLIST_PATH]);
}

fn validate_repo_hygiene_stage(repo: &std::path::Path, rels: &[&str]) {
    let mut cmd = std::process::Command::new("git");
    cmd.arg("-C").arg(repo).arg("add").args(rels);
    assert!(cmd.status().unwrap().success(), "git add {rels:?}");
}

fn validate_repo_hygiene_valid_config() -> &'static str {
    r#"
default = "codex"

[[agents]]
id = "codex"
cmd = "codex-acp"

[server]

[[workflows]]
id = "review"

[[workflows.nodes]]
id = "n"
agent = "codex"
prompt_file = "../prompts/project.md"
"#
}

fn validate_repo_hygiene_write_valid_artifacts(repo: &std::path::Path) {
    validate_repo_hygiene_write(
        repo,
        "examples/good.toml",
        validate_repo_hygiene_valid_config(),
    );
    validate_repo_hygiene_write(repo, "prompts/project.md", "review this\n");
    validate_repo_hygiene_stage(repo, &["examples/good.toml", "prompts/project.md"]);
    validate_repo_hygiene_write_allowlist(repo, &["examples/good.toml", "prompts/project.md"]);
}

#[test]
fn validate_repo_hygiene_parse_validate_args_modes() {
    match super::parse_validate_args(&[]).unwrap() {
        super::ValidateMode::Config {
            config,
            examples_policy,
            project_markers,
        } => {
            assert_eq!(config, std::path::PathBuf::from(super::CONFIG_PATH));
            assert_eq!(examples_policy, super::ExamplesPolicy::Off);
            assert!(project_markers.is_empty());
        }
        other => panic!("expected config mode, got {other:?}"),
    }

    match super::parse_validate_args(&validate_repo_hygiene_args(&[
        "--repo-hygiene",
        "--artifact-allowlist",
        ".github/workflow-artifact-allowlist.txt",
    ]))
    .unwrap()
    {
        super::ValidateMode::RepoHygiene {
            allowlist_path: Some(path),
        } => assert_eq!(
            path,
            std::path::PathBuf::from(".github/workflow-artifact-allowlist.txt")
        ),
        other => panic!("expected repo hygiene mode, got {other:?}"),
    }

    for args in [
        &["--repo-hygiene", "--config", "x"][..],
        &["--repo-hygiene", "--examples-policy", "warn"][..],
        &["--repo-hygiene", "--project-marker", "x"][..],
        &[
            "--repo-hygiene",
            "--examples-policy",
            "warn",
            "--project-marker",
            "x",
        ][..],
        &["--artifact-allowlist", "x"][..],
    ] {
        let err = super::parse_validate_args(&validate_repo_hygiene_args(args))
            .unwrap_err()
            .to_string();
        assert!(err.contains(super::VALIDATE_USAGE));
    }

    match super::parse_validate_args(&validate_repo_hygiene_args(&[
        "--project-marker",
        "prism-mcp",
    ]))
    .unwrap()
    {
        super::ValidateMode::Config {
            examples_policy,
            project_markers,
            ..
        } => {
            assert_eq!(examples_policy, super::ExamplesPolicy::Warn);
            assert_eq!(project_markers, vec!["prism-mcp".to_string()]);
        }
        other => panic!("expected config mode, got {other:?}"),
    }

    assert!(super::VALIDATE_USAGE.contains("--repo-hygiene"));
    assert!(super::VALIDATE_USAGE.contains("/tmp (or /private/tmp on macOS)"));
}

#[test]
fn validate_repo_hygiene_allowlist_parser_rejects_bad_content() {
    let parsed = super::parse_artifact_allowlist("examples/a.toml\r\nprompts/a.md\r\n").unwrap();
    assert_eq!(parsed.len(), 2);
    assert!(parsed.contains("examples/a.toml"));
    assert!(parsed.contains("prompts/a.md"));

    for (raw, expected) in [
        ("\n", "blank line"),
        ("examples/a.toml\nexamples/a.toml\n", "duplicate"),
        ("prompts/a.md\nexamples/a.toml\n", "not sorted"),
        ("/tmp/a.toml\n", "relative"),
        ("examples/nested/foo.toml\n", "outside root"),
        ("prompts/nested/foo.md\n", "outside root"),
        ("examples/foo.md\n", "outside root"),
        ("other/foo.toml\n", "outside root"),
        ("examples/résumé.toml\n", "ASCII"),
        ("\u{FEFF}examples/a.toml\n", "UTF-8 BOM"),
    ] {
        let err = super::parse_artifact_allowlist(raw)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(expected),
            "expected {expected:?} in error {err:?}"
        );
    }
}

#[test]
fn validate_repo_hygiene_allowlist_comparison_and_report_format() {
    let tracked: BTreeSet<String> = ["examples/a.toml", "prompts/a.md"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let allowlist = tracked.clone();
    super::ensure_artifact_allowlist_matches(&tracked, &allowlist, DEFAULT_ARTIFACT_ALLOWLIST_PATH)
        .unwrap();

    let stale: BTreeSet<String> = ["examples/missing.toml", "prompts/a.md"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let err = super::ensure_artifact_allowlist_matches(&tracked, &stale, "custom/allowlist.txt")
        .unwrap_err()
        .to_string();
    assert!(err.contains("examples/a.toml"));
    assert!(err.contains("examples/missing.toml"));
    assert!(err.contains("> 'custom/allowlist.txt'"));
    assert!(
        super::artifact_allowlist_regeneration_command("custom/my allowlist.txt")
            .contains("> 'custom/my allowlist.txt'")
    );

    let report = super::RepoHygieneReport {
        allowlist_path: std::path::PathBuf::from(".github/workflow-artifact-allowlist.txt"),
        allowlist_rel: ".github/workflow-artifact-allowlist.txt".to_string(),
        tracked_artifact_count: 2,
        validated_example_config_count: 1,
    };
    let output = super::format_repo_hygiene_report(&report);
    assert!(output.contains("allowlist: .github/workflow-artifact-allowlist.txt"));
    assert!(output.contains("tracked_artifacts: 2"));
    assert!(output.contains("validated_example_configs: 1"));
}

#[test]
fn validate_repo_hygiene_git_backed_checks_cover_artifacts() {
    let (_td, repo) = validate_repo_hygiene_temp_repo();
    validate_repo_hygiene_write_valid_artifacts(&repo);
    let report = super::validate_repo_hygiene_at(&repo, None).unwrap();
    assert_eq!(report.tracked_artifact_count, 2);
    assert_eq!(report.validated_example_config_count, 1);

    let (_td, repo) = validate_repo_hygiene_temp_repo();
    validate_repo_hygiene_write_allowlist(&repo, &[]);
    validate_repo_hygiene_write(&repo, "examples/local.toml", "local\n");
    let err = super::validate_repo_hygiene_at(&repo, None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("untracked root workflow artifacts"));
    assert!(err.contains("examples/local.toml"));

    let (_td, repo) = validate_repo_hygiene_temp_repo();
    validate_repo_hygiene_write_allowlist(&repo, &[]);
    validate_repo_hygiene_write(&repo, "prompts/local.md", "local\n");
    let err = super::validate_repo_hygiene_at(&repo, None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("prompts/local.md"));

    let (_td, repo) = validate_repo_hygiene_temp_repo();
    validate_repo_hygiene_write_allowlist(&repo, &[]);
    validate_repo_hygiene_write(&repo, ".gitignore", "examples/*.toml\n");
    validate_repo_hygiene_stage(&repo, &[".gitignore"]);
    validate_repo_hygiene_write(&repo, "examples/ignored.toml", "ignored\n");
    let err = super::validate_repo_hygiene_at(&repo, None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("examples/ignored.toml"));

    let (_td, repo) = validate_repo_hygiene_temp_repo();
    validate_repo_hygiene_write(repo.as_path(), DEFAULT_ARTIFACT_ALLOWLIST_PATH, "");
    let err = super::validate_repo_hygiene_at(&repo, None)
        .unwrap_err()
        .to_string();
    assert!(err.contains(
        "artifact allowlist .github/workflow-artifact-allowlist.txt is not tracked by git"
    ));

    let (_td, repo) = validate_repo_hygiene_temp_repo();
    validate_repo_hygiene_write_valid_artifacts(&repo);
    validate_repo_hygiene_write(
        &repo,
        DEFAULT_ARTIFACT_ALLOWLIST_PATH,
        "examples/good.toml\nexamples/missing.toml\nprompts/project.md\n",
    );
    let err = super::validate_repo_hygiene_at(&repo, None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("unstaged changes"));
    assert!(err.contains(DEFAULT_ARTIFACT_ALLOWLIST_PATH));

    let (_td, repo) = validate_repo_hygiene_temp_repo();
    validate_repo_hygiene_write_valid_artifacts(&repo);
    validate_repo_hygiene_write(&repo, "examples/good.toml", "not toml");
    let err = super::validate_repo_hygiene_at(&repo, None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("unstaged changes"));
    assert!(err.contains("examples/good.toml"));

    let (_td, repo) = validate_repo_hygiene_temp_repo();
    let external = repo
        .parent()
        .unwrap()
        .join("external-workflow-artifact-allowlist.txt");
    std::fs::write(&external, "").unwrap();
    let err = super::validate_repo_hygiene_at(&repo, Some(&external))
        .unwrap_err()
        .to_string();
    assert!(err.contains("must live under repository root"));

    #[cfg(unix)]
    {
        let (_td, repo) = validate_repo_hygiene_temp_repo();
        validate_repo_hygiene_write_valid_artifacts(&repo);
        let external = repo.parent().unwrap().join("external-allowlist.txt");
        std::fs::write(&external, "examples/good.toml\nprompts/project.md\n").unwrap();
        let symlink_rel = ".github/symlink-allowlist.txt";
        std::os::unix::fs::symlink(&external, repo.join(symlink_rel)).unwrap();
        validate_repo_hygiene_stage(&repo, &[symlink_rel]);
        let err = super::validate_repo_hygiene_at(&repo, Some(std::path::Path::new(symlink_rel)))
            .unwrap_err()
            .to_string();
        assert!(err.contains("resolves outside repository root"));
    }

    let (_td, repo) = validate_repo_hygiene_temp_repo();
    validate_repo_hygiene_write_valid_artifacts(&repo);
    validate_repo_hygiene_write_allowlist(&repo, &["prompts/project.md"]);
    let err = super::validate_repo_hygiene_at(&repo, None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("tracked artifacts missing from allowlist"));
    assert!(err.contains("examples/good.toml"));

    let (_td, repo) = validate_repo_hygiene_temp_repo();
    validate_repo_hygiene_write_valid_artifacts(&repo);
    validate_repo_hygiene_write_allowlist(
        &repo,
        &[
            "examples/good.toml",
            "examples/missing.toml",
            "prompts/project.md",
        ],
    );
    let err = super::validate_repo_hygiene_at(&repo, None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("allowlist entries without tracked files"));
    assert!(err.contains("examples/missing.toml"));

    let (_td, repo) = validate_repo_hygiene_temp_repo();
    validate_repo_hygiene_write_allowlist(&repo, &[]);
    validate_repo_hygiene_write(&repo, "examples/sample-input.md", "sample\n");
    super::validate_repo_hygiene_at(&repo, None).unwrap();

    let (_td, repo) = validate_repo_hygiene_temp_repo();
    let err = super::validate_repo_hygiene_at(&repo, None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("artifact allowlist not found"));
    assert!(err.contains("repository root"));

    let (_td, repo) = validate_repo_hygiene_temp_repo();
    validate_repo_hygiene_write(&repo, "examples/bad.toml", "not toml");
    validate_repo_hygiene_stage(&repo, &["examples/bad.toml"]);
    validate_repo_hygiene_write_allowlist(&repo, &["examples/bad.toml"]);
    let err = super::validate_repo_hygiene_at(&repo, None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("tracked example configs failed validation"));
    assert!(err.contains("examples/bad.toml"));
}

#[test]
fn validate_rejects_invalid_startup_only_sections() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("a2a-bridge.toml");
    let base = "default=\"codex\"\n[[agents]]\nid=\"codex\"\ncmd=\"codex-acp\"\n[server]\n";

    std::fs::write(
        &cfg,
        format!("{base}\n[batch]\nmax_concurrent = 0\n").as_bytes(),
    )
    .unwrap();
    let err = super::validate_config_file(
        &cfg,
        super::ExamplesPolicy::Off,
        &[],
        super::ValidationScope::Startup,
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("[batch] max_concurrent"),
        "batch validation should match serve/mcp startup"
    );

    std::fs::write(
        &cfg,
        format!("{base}\n[worktrees]\nenabled = true\n").as_bytes(),
    )
    .unwrap();
    let err = super::validate_config_file(
        &cfg,
        super::ExamplesPolicy::Off,
        &[],
        super::ValidationScope::Startup,
    )
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("[worktrees] enabled requires allowed_cwd_root"),
        "worktree validation should match serve/mcp startup"
    );
}

#[test]
fn startup_validation_skips_language_profile_details() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("a2a-bridge.toml");
    std::fs::write(
        &cfg,
        r#"
default = "codex"

[[agents]]
id = "codex"
cmd = "codex-acp"

[server]

[[languages]]
id = "rust"
fetch = "cargo fetch --locked"
warm_cache = "a2a-test-cache"
dep_cache_path = "/cargo"
verify_cache_path = "/verify"
"#,
    )
    .unwrap();

    super::validate_config_file(
        &cfg,
        super::ExamplesPolicy::Off,
        &[],
        super::ValidationScope::Startup,
    )
    .unwrap();
    let err = super::validate_config_file(
        &cfg,
        super::ExamplesPolicy::Off,
        &[],
        super::ValidationScope::Full,
    )
    .unwrap_err();
    assert!(err.to_string().contains("language profiles"));
}

#[test]
fn startup_validation_still_catches_a_warm_cache_verify_cache_alias() {
    // F-1 item 3 review fix: the alias rejection moved from `language_profiles` (only reached under
    // `ValidationScope::Full`, e.g. `a2a-bridge validate --config`) into `RegistryConfig::parse`
    // itself — so `serve`/`mcp`'s OWN boot preflight (`ValidationScope::Startup`, which the PRECEDING
    // test proves skips `language_profiles`'s OTHER checks) still refuses an aliased config, instead
    // of booting a server that will silently corrupt a shared cache volume the first time `implement`
    // runs against it.
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("a2a-bridge.toml");
    std::fs::write(
        &cfg,
        r#"
default = "codex"

[[agents]]
id = "codex"
cmd = "codex-acp"

[server]

[verify]
image = "i"
cache = "shared-cache"
egress = "open"

[[languages]]
id = "rust"
fetch = "cargo fetch --locked"
warm_cache = "shared-cache"
dep_cache_path = "/cargo"
verify_cache_path = "/verify"
[[languages.verify]]
name = "t"
cmd = "cargo test"
"#,
    )
    .unwrap();

    // ValidationScope::Startup is EXACTLY what serve_cmd/mcp_cmd run at their own boot, before ever
    // reaching FileConfigSource::load — this is the operator-visible surface the review asked for.
    let err = super::validate_config_file(
        &cfg,
        super::ExamplesPolicy::Off,
        &[],
        super::ValidationScope::Startup,
    )
    .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("warm_cache"), "{msg}");
    assert!(msg.contains("[verify].cache"), "{msg}");

    // `validate --config` (ValidationScope::Full, config.rs's own suite already covers the direct
    // RegistryConfig::parse case) surfaces the identical rejection.
    let err = super::validate_config_file(
        &cfg,
        super::ExamplesPolicy::Off,
        &[],
        super::ValidationScope::Full,
    )
    .unwrap_err();
    assert!(err.to_string().contains("warm_cache"), "{err}");
}

#[test]
fn examples_policy_flags_project_specific_examples() {
    let dir = tempfile::tempdir().unwrap();
    let examples = dir.path().join("examples");
    std::fs::create_dir(&examples).unwrap();
    let cfg = examples.join("project.toml");
    std::fs::write(
        &cfg,
        "command = \"/Users/wesleyjinks/code/slicing/target/release/prism-mcp\"",
    )
    .unwrap();
    let matched = super::has_project_marker_in_examples(
        &cfg,
        "command = \"/Users/wesleyjinks/code/slicing/target/release/prism-mcp\"",
        &["code/slicing".to_string()],
    );
    assert!(
        matched,
        "examples policy should flag project-specific material in examples/"
    );
}

#[test]
fn examples_policy_uses_runtime_examples_path() {
    let dir = tempfile::tempdir().unwrap();
    let examples = dir.path().join("examples");
    std::fs::create_dir(&examples).unwrap();
    let cfg = examples.join("project.toml");
    std::fs::write(&cfg, "command = \"prism-mcp\"\n").unwrap();
    assert!(super::has_project_marker_in_examples(
        &cfg,
        "command = \"prism-mcp\"\n",
        &["prism-mcp".to_string()],
    ));
    let warnings = super::examples_policy_warning_for_config(&std::fs::canonicalize(&cfg).unwrap());
    assert!(
        warnings
            .first()
            .is_some_and(|w| w.contains(&examples.to_string_lossy().to_string())),
        "policy warning should derive the examples root from the runtime config path"
    );
}

#[test]
fn examples_policy_rejects_empty_markers() {
    assert!(
        super::finalize_examples_policy(Some(super::ExamplesPolicy::Deny), &["".to_string()])
            .is_err()
    );
    assert!(super::finalize_examples_policy(
        Some(super::ExamplesPolicy::Warn),
        &["   ".to_string()]
    )
    .is_err());
}

#[test]
fn examples_policy_explicit_off_does_not_promote_markers() {
    assert_eq!(
        super::finalize_examples_policy(None, &["prism-mcp".to_string()]).unwrap(),
        super::ExamplesPolicy::Warn
    );
    assert_eq!(
        super::finalize_examples_policy(
            Some(super::ExamplesPolicy::Off),
            &["prism-mcp".to_string()]
        )
        .unwrap(),
        super::ExamplesPolicy::Off
    );
}

#[test]
fn examples_policy_scans_resolved_workflow_prompt_files() {
    let dir = tempfile::tempdir().unwrap();
    let examples = dir.path().join("examples");
    let prompts = dir.path().join("prompts");
    std::fs::create_dir(&examples).unwrap();
    std::fs::create_dir(&prompts).unwrap();
    std::fs::write(prompts.join("project.md"), "use prism-mcp here\n").unwrap();
    let cfg = examples.join("project.toml");
    std::fs::write(
        &cfg,
        r#"
default = "codex"

[[agents]]
id = "codex"
cmd = "codex-acp"

[server]

[[workflows]]
id = "review"

[[workflows.nodes]]
id = "n"
agent = "codex"
prompt_file = "../prompts/project.md"
"#,
    )
    .unwrap();

    let err = super::validate_config_file(
        &cfg,
        super::ExamplesPolicy::Deny,
        &["prism-mcp".to_string()],
        super::ValidationScope::Full,
    )
    .unwrap_err();
    assert!(err.to_string().contains("examples policy denied"));
}

#[test]
fn examples_policy_scans_named_prompt_files_even_when_unused() {
    let dir = tempfile::tempdir().unwrap();
    let examples = dir.path().join("examples");
    let prompts = dir.path().join("prompts");
    std::fs::create_dir(&examples).unwrap();
    std::fs::create_dir(&prompts).unwrap();
    std::fs::write(prompts.join("named.md"), "marker: prism-mcp\n").unwrap();
    let cfg = examples.join("project.toml");
    std::fs::write(
        &cfg,
        r#"
default = "codex"

[[agents]]
id = "codex"
cmd = "codex-acp"

[server]

[[prompts]]
id = "project"
file = "../prompts/named.md"
"#,
    )
    .unwrap();

    let err = super::validate_config_file(
        &cfg,
        super::ExamplesPolicy::Deny,
        &["prism-mcp".to_string()],
        super::ValidationScope::Full,
    )
    .unwrap_err();
    assert!(err.to_string().contains("examples policy denied"));
}

#[test]
fn brief_lint_warn_only_allows_violation_and_strict_rejects() {
    let report = bridge_core::brief_lint::lint_brief(
        "The root cause is settled. Treat this as given.",
        bridge_core::brief_lint::BriefLintKind::RunWorkflow,
    );
    assert!(report.has_violations());
    assert!(super::enforce_strict_brief_lint("run-workflow", &report, false).is_ok());
    let err = super::enforce_strict_brief_lint("run-workflow", &report, true)
        .unwrap_err()
        .to_string();
    assert!(err.contains("--strict-brief rejected"));
}

#[test]
fn run_workflow_harvest_audit_store_uses_git_artifact_without_configured_store() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join(".git")).unwrap();
    let cfg = RegistryConfig::parse("default=\"k\"\n[[agents]]\nid=\"k\"\ncmd=\"k\"\n[server]\n")
        .unwrap();
    let (store, path) =
        super::run_workflow_harvest_audit_store(&cfg, None, dir.path(), dir.path(), "run-1", true)
            .unwrap();

    let path = path.expect("enabled harvest should expose an audit store path");
    assert!(store.retains_audit_records());
    assert_eq!(
        path,
        dir.path()
            .join(".git")
            .join("a2a-bridge")
            .join("run-workflow")
            .join("run-1")
            .join("harvest-audit.sqlite")
    );
    assert!(path.exists(), "SQLite audit store should be materialized");
}

#[test]
fn run_workflow_harvest_audit_store_does_not_create_configured_parent() {
    let dir = tempfile::tempdir().unwrap();
    let configured = dir
        .path()
        .join("configured")
        .join("missing-parent")
        .join("harvest.sqlite");
    let cfg = RegistryConfig::parse(&format!(
        "default=\"k\"\n[[agents]]\nid=\"k\"\ncmd=\"k\"\n[server]\n[store]\npath={configured:?}\n"
    ))
    .unwrap();

    let error =
        super::run_workflow_harvest_audit_store(&cfg, None, dir.path(), dir.path(), "run-1", true)
            .err()
            .expect("an unavailable configured store must refuse harvest setup");

    assert!(error.to_string().contains("was not admitted"), "{error}");
    assert!(
        !configured.parent().unwrap().exists(),
        "the configured store parent must remain absent"
    );
}

#[test]
fn run_workflow_harvest_audit_store_does_not_reopen_rejected_configured_store() {
    fn user_schema(path: &std::path::Path) -> Vec<(String, String, String)> {
        let connection = rusqlite::Connection::open(path).unwrap();
        let mut statement = connection
            .prepare(
                "SELECT type, name, COALESCE(sql, '')
                     FROM sqlite_schema
                     WHERE name NOT GLOB 'sqlite_*'
                     ORDER BY type COLLATE BINARY, name COLLATE BINARY",
            )
            .unwrap();
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    }

    let dir = tempfile::tempdir().unwrap();
    let configured = dir.path().join("malformed-configured.sqlite");
    drop(SqliteStore::open(&configured).unwrap());
    let connection = rusqlite::Connection::open(&configured).unwrap();
    connection
        .execute_batch(
            "DROP TABLE task_attempt_locators;
                 DROP TABLE attempt_identities;
                 DROP TABLE workflow_attempt_summaries;
                 DROP TABLE workflow_history_attachment;
                 DROP TABLE workflow_history_rewrite_reserve;
                 ALTER TABLE sessions DROP COLUMN session_id;",
        )
        .unwrap();
    drop(connection);
    let typed_error = SqliteStore::open_configured_history_read_only(&configured)
        .err()
        .expect("the malformed configured store must fail typed admission");
    assert_eq!(
        typed_error.reason,
        bridge_core::workflow_history::LedgerUnavailableReason::Corruption
    );
    let before = user_schema(&configured);
    let cfg = RegistryConfig::parse(&format!(
        "default=\"k\"\n[[agents]]\nid=\"k\"\ncmd=\"k\"\n[server]\n[store]\npath={configured:?}\n"
    ))
    .unwrap();

    let outcome =
        super::run_workflow_harvest_audit_store(&cfg, None, dir.path(), dir.path(), "run-1", true);

    assert!(
        outcome.is_err(),
        "harvest setup must not reopen a configured path after typed admission failed"
    );
    assert_eq!(
        user_schema(&configured),
        before,
        "harvest setup mutated the rejected configured store"
    );
}

#[test]
fn run_workflow_harvest_audit_store_reuses_admitted_configured_store() {
    let dir = tempfile::tempdir().unwrap();
    let configured = dir.path().join("configured.sqlite");
    let admitted = Arc::new(SqliteStore::open_shared_history(&configured).unwrap());
    let cfg = RegistryConfig::parse(&format!(
        "default=\"k\"\n[[agents]]\nid=\"k\"\ncmd=\"k\"\n[server]\n[store]\npath={configured:?}\n"
    ))
    .unwrap();

    let (store, path) = super::run_workflow_harvest_audit_store(
        &cfg,
        Some(admitted),
        dir.path(),
        dir.path(),
        "run-1",
        true,
    )
    .unwrap();

    assert!(store.retains_audit_records());
    assert_eq!(path.as_deref(), Some(configured.as_path()));
}

#[test]
fn brief_lint_writes_run_workflow_sidecar_artifact() {
    let out = temp_task_spec_path("brief-lint-run-workflow-out.md");
    let _ = std::fs::remove_file(&out);
    let artifact = super::run_workflow_brief_lint_artifact_path(&out);
    let _ = std::fs::remove_file(&artifact);
    let report = bridge_core::brief_lint::lint_brief(
        "Choose one:
A) Stop.
B) Continue.",
        bridge_core::brief_lint::BriefLintKind::RunWorkflow,
    );
    super::write_run_workflow_brief_lint_artifact(Some(&out), None, None, &report, false);
    let json = std::fs::read_to_string(&artifact).unwrap();
    assert!(json.contains("option-menu"));
    let _ = std::fs::remove_file(&artifact);
}

#[test]
fn brief_lint_writes_run_workflow_git_artifact_and_sidecar_with_out() {
    let root = temp_task_spec_path("brief-lint-run-workflow-out-root");
    let out = temp_task_spec_path("brief-lint-run-workflow-out.md");
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_file(&out);
    std::fs::create_dir_all(root.join(".git")).unwrap();
    let run_artifact = super::run_workflow_brief_lint_run_artifact_path(&root, "run-1").unwrap();
    let sidecar = super::run_workflow_brief_lint_artifact_path(&out);
    let _ = std::fs::remove_file(&sidecar);
    let report = bridge_core::brief_lint::lint_brief(
        "Choose one:
A) Stop.
B) Continue.",
        bridge_core::brief_lint::BriefLintKind::RunWorkflow,
    );
    super::write_run_workflow_brief_lint_artifact(
        Some(&out),
        Some(&root),
        Some("run-1"),
        &report,
        false,
    );
    let run_json = std::fs::read_to_string(&run_artifact).unwrap();
    let sidecar_json = std::fs::read_to_string(&sidecar).unwrap();
    assert!(run_json.contains("option-menu"));
    assert!(sidecar_json.contains("option-menu"));
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_file(&sidecar);
}

#[test]
fn brief_lint_writes_run_workflow_git_artifact_without_out() {
    let root = temp_task_spec_path("brief-lint-run-workflow-root");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join(".git")).unwrap();
    let artifact = super::run_workflow_brief_lint_run_artifact_path(&root, "run-1").unwrap();
    let report = bridge_core::brief_lint::lint_brief(
        "Choose one:\nA) Stop.\nB) Continue.",
        bridge_core::brief_lint::BriefLintKind::RunWorkflow,
    );
    super::write_run_workflow_brief_lint_artifact(None, Some(&root), Some("run-1"), &report, false);
    let json = std::fs::read_to_string(&artifact).unwrap();
    assert!(json.contains("option-menu"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn brief_lint_writes_clean_run_workflow_git_artifact_without_out() {
    let root = temp_task_spec_path("brief-lint-run-workflow-clean-root");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join(".git")).unwrap();
    let artifact = super::run_workflow_brief_lint_run_artifact_path(&root, "clean").unwrap();
    let report = bridge_core::brief_lint::lint_brief(
        "Review the implementation and report any findings.",
        bridge_core::brief_lint::BriefLintKind::RunWorkflow,
    );
    assert!(report.is_empty());
    super::write_run_workflow_brief_lint_artifact(None, Some(&root), Some("clean"), &report, false);
    let json = std::fs::read_to_string(&artifact).unwrap();
    assert!(json.contains("\"findings\": []"));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn brief_lint_writes_implement_clone_artifact() {
    let clone = temp_task_spec_path("brief-lint-implement-clone");
    let _ = std::fs::remove_dir_all(&clone);
    std::fs::create_dir_all(clone.join(".git")).unwrap();
    let report = bridge_core::brief_lint::lint_brief(
        "The root cause is settled.",
        bridge_core::brief_lint::BriefLintKind::Implement,
    );
    super::write_implement_brief_lint_artifact(&clone, &report, false);
    let json = std::fs::read_to_string(clone.join(".git/a2a-bridge/brief-lint.json")).unwrap();
    assert!(json.contains("premise-without-license"));
    let _ = std::fs::remove_dir_all(&clone);
}

#[test]
fn read_input_file() {
    let path = temp_task_spec_path("read-input-file");
    std::fs::write(&path, "raw file contents\n").unwrap();
    let raw = super::read_input(&path.to_string_lossy()).unwrap();
    assert_eq!(raw, "raw file contents\n");
    let _ = std::fs::remove_file(&path);
}

#[test]
fn task_spec_template_round_trips() {
    let t = bridge_core::task_spec::template("implement").unwrap();
    assert!(bridge_core::task_spec::parse(&t).is_ok());
    assert!(bridge_core::task_spec::task_types().contains(&"implement"));
}

// ===== E8a — prompt CLI (T7..T9) =====

#[test]
fn prompt_list_sorts_ids_no_file_io() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("a2a-bridge.toml");
    // `file` points at a MISSING file — `list` must still work (no read).
    std::fs::write(
        &cfg,
        "default=\"codex\"\n[[agents]]\nid=\"codex\"\ncmd=\"codex-acp\"\n\
            [[prompts]]\nid=\"zeta\"\nfile=\"missing.md\"\ndescription=\"z\"\n\
            [[prompts]]\nid=\"alpha\"\ntext=\"hi\"\n[server]\naddr=\"127.0.0.1:8080\"\n",
    )
    .unwrap();
    let out = super::prompt_list_lines(&cfg).unwrap();
    assert_eq!(
        out,
        vec![
            "alpha — (no description)".to_string(),
            "zeta — z".to_string()
        ]
    );
}

#[test]
fn prompt_show_resolves_one_and_errors_on_unknown() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("r.md"), "REVIEW {{input}}\n").unwrap();
    let cfg = dir.path().join("a2a-bridge.toml");
    std::fs::write(
        &cfg,
        "default=\"codex\"\n[[agents]]\nid=\"codex\"\ncmd=\"codex-acp\"\n\
            [[prompts]]\nid=\"rev\"\nfile=\"r.md\"\n[[prompts]]\nid=\"s\"\ntext=\"hi\"\n\
            [server]\naddr=\"127.0.0.1:8080\"\n",
    )
    .unwrap();
    assert_eq!(
        super::prompt_show_text(&cfg, "rev").unwrap(),
        "REVIEW {{input}}\n"
    );
    assert_eq!(super::prompt_show_text(&cfg, "s").unwrap(), "hi");
    let err = super::prompt_show_text(&cfg, "ghost")
        .unwrap_err()
        .to_string();
    assert!(err.contains("ghost") && err.contains("rev")); // unknown + available ids
}

#[test]
fn prompt_cmd_dispatch_help_unknown_sub_and_strict_args() {
    let s = |a: &str| a.to_string();
    assert!(super::prompt_cmd(&[s("--help")]).is_ok());
    assert!(super::prompt_cmd(&[s("bogus")]).is_err());
    assert!(super::prompt_cmd(&[]).is_err()); // missing subcommand
    assert!(super::prompt_cmd(&[s("show"), s("x"), s("--resolved")]).is_err());
    assert!(super::prompt_cmd(&[s("list"), s("--bogusflag")]).is_err());
    assert!(super::prompt_cmd(&[s("list"), s("extra")]).is_err());
    assert!(super::prompt_cmd(&[s("show"), s("a"), s("b")]).is_err());
}

fn temp_task_spec_path(label: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("a2a-{label}-{}-{nanos}.md", std::process::id()))
}

fn valid_implement_task_spec() -> &'static str {
    "\
---
task-type: implement
---
# Add task-spec CLI

## Description
Add the task-spec command.

## Acceptance Criteria
The command prints schemas, templates, and validates input.
"
}

// ---- Task 10: task watch <id> arg-parsing ----

/// `task watch <id>` with no optional flags: id parsed, url defaults, from is None.
#[test]
fn task_watch_parses_id_only() {
    // Simulate the args slice that task_cmd receives: ["watch", "<id>"]
    let args = vec!["watch".to_string(), "task-abc-123".to_string()];
    let sub = args.first().map(|s| s.as_str()).unwrap();
    assert_eq!(sub, "watch");

    let id = args.get(1).cloned().expect("id present");
    assert_eq!(id, "task-abc-123");

    let url = flag(&args, "--url").unwrap_or("http://127.0.0.1:8080");
    assert_eq!(url, "http://127.0.0.1:8080");

    let from: Option<i64> = flag(&args, "--from").and_then(|s| s.parse().ok());
    assert!(from.is_none());
}

/// `task watch <id> --url <url>` overrides the default url.
#[test]
fn task_watch_parses_url_override() {
    let args = vec![
        "watch".to_string(),
        "task-abc-123".to_string(),
        "--url".to_string(),
        "http://10.0.0.1:9090".to_string(),
    ];
    let id = args.get(1).cloned().expect("id present");
    assert_eq!(id, "task-abc-123");

    let url = flag(&args, "--url").unwrap_or("http://127.0.0.1:8080");
    assert_eq!(url, "http://10.0.0.1:9090");
}

/// `task watch <id> --from <seq>` parses the cursor as i64.
#[test]
fn task_watch_parses_from_cursor() {
    let args = vec![
        "watch".to_string(),
        "task-abc-123".to_string(),
        "--from".to_string(),
        "42".to_string(),
    ];
    let from: Option<i64> = flag(&args, "--from").and_then(|s| s.parse().ok());
    assert_eq!(from, Some(42));
}

/// `task watch <id> --url <u> --from <seq>` — all three fields parse together.
#[test]
fn task_watch_parses_all_fields() {
    let args = vec![
        "watch".to_string(),
        "task-xyz".to_string(),
        "--url".to_string(),
        "http://bridge:8080".to_string(),
        "--from".to_string(),
        "7".to_string(),
    ];
    let id = args.get(1).cloned().expect("id");
    let url = flag(&args, "--url").unwrap_or("http://127.0.0.1:8080");
    let from: Option<i64> = flag(&args, "--from").and_then(|s| s.parse().ok());

    assert_eq!(id, "task-xyz");
    assert_eq!(url, "http://bridge:8080");
    assert_eq!(from, Some(7));
}

/// Missing `<id>` after `watch` returns an error (mirrors `task get` behaviour).
#[test]
fn task_watch_missing_id_is_error() {
    let args = ["watch".to_string()];
    let result = args.get(1).cloned().ok_or("task watch: missing <id>");
    assert!(result.is_err());
}

// ── Activity liveness I3: the client heartbeat ───────────────────────────

/// I3: `submit` asks for a watched turn exactly while its heartbeat is on, and the
/// heartbeat flags never become the route.
#[test]
fn submit_sends_client_watching_only_while_the_heartbeat_is_on() {
    let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
    let raw: Vec<String> = ["--heartbeat-secs", "30", "review", "--input", "brief.md"]
        .iter()
        .map(|arg| arg.to_string())
        .collect();
    let args = heartbeat::strip_heartbeat_flags(&raw);

    let on = super::submit_message(&args, &identity, "go".into(), true);
    assert_eq!(on["metadata"]["a2a-bridge.client_watching"], "true");
    assert_eq!(on["metadata"]["a2a-bridge.skill"], "review");
    assert_eq!(on["taskId"], identity.execution_id.as_str());

    let off = super::submit_message(&args, &identity, "go".into(), false);
    assert!(off["metadata"].get("a2a-bridge.client_watching").is_none());
    assert_eq!(
        heartbeat::heartbeat_interval(&raw, None),
        Ok(Some(Duration::from_secs(30)))
    );
}

#[test]
fn worktrees_mask_the_fork_capability_from_the_catalog() {
    let caps = |fork| bridge_core::catalog::AgentCaps {
        fork,
        ..Default::default()
    };
    let mut catalog = bridge_core::catalog::ModelCatalog::from([
        ("a".to_owned(), caps(true)),
        ("b".to_owned(), caps(false)),
    ]);
    super::mask_fork_for_worktrees(&mut catalog, false);
    assert!(catalog["a"].fork);
    super::mask_fork_for_worktrees(&mut catalog, true);
    assert!(catalog.values().all(|c| !c.fork));
}

#[test]
fn issue267_cli_handoff_and_preview() {
    let args = "--input brief --context dest --agent target --handoff-from old"
        .split_whitespace()
        .map(String::from)
        .collect::<Vec<_>>();
    super::validate_handoff_args(&args).unwrap();
    assert!(super::validate_handoff_args(&args[..7]).is_err());
    assert!(super::validate_handoff_args(&args[4..]).is_err());
    let msg = super::submit_message(
        &args,
        &bridge_core::ids::AttemptIdentity::initial().unwrap(),
        "continue".into(),
        false,
    );
    assert_eq!(msg["metadata"]["a2a-bridge.handoff_from"], "old");
    assert!(msg["metadata"].get("a2a-bridge.skill").is_none());
    assert_eq!(
        super::build_session_rpc(&["handoff-preview".into(), "old".into()]).unwrap(),
        (
            "SessionHandoffPreview",
            serde_json::json!({"contextId":"old"})
        )
    );
    assert_eq!(
        super::build_session_rpc(&["list".into()]).unwrap(),
        ("SessionList", serde_json::json!({}))
    );
}

/// `submit --fork-from` sets the bridge-private fork key, names the new context with
/// `--context`, and is documented in the help text; its value is never taken for the skill.
#[test]
fn submit_fork_from_sets_the_fork_key_and_is_documented() {
    let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
    let args: Vec<String> = [
        "--input",
        "brief.md",
        "--fork-from",
        "src",
        "--context",
        "child",
    ]
    .iter()
    .map(|arg| arg.to_string())
    .collect();
    let message = super::submit_message(&args, &identity, "go".into(), false);
    assert_eq!(message["metadata"]["a2a-bridge.fork_from"], "src");
    assert_eq!(message["contextId"], "child");
    assert!(
        message["metadata"].get("a2a-bridge.skill").is_none(),
        "{message:?}"
    );

    let plain: Vec<String> = ["--input", "brief.md"]
        .iter()
        .map(|a| a.to_string())
        .collect();
    let message = super::submit_message(&plain, &identity, "go".into(), false);
    assert!(message["metadata"].get("a2a-bridge.fork_from").is_none());

    assert!(super::SUBMIT_USAGE.contains("--fork-from <id>"));
    assert!(super::SUBMIT_USAGE.contains("a2a-bridge.fork_from"));
}

/// Only a `--fork-from` submit prints the new context id; a plain submit's output is unchanged
/// even when the server's reply carries a context id.
#[test]
fn submit_prints_the_context_id_only_for_a_fork() {
    let args = |list: &[&str]| list.iter().map(|a| a.to_string()).collect::<Vec<_>>();
    let reply = serde_json::json!({"result": {"task": {"id": "t", "contextId": "c"}}});
    let fork = args(&["--input", "brief.md", "--fork-from", "src"]);
    let plain = args(&["--input", "brief.md"]);
    assert_eq!(super::forked_context_id(&fork, &reply), Some("c"));
    assert_eq!(super::forked_context_id(&plain, &reply), None);
    let no_context = serde_json::json!({"result": {"task": {"id": "t"}}});
    assert_eq!(super::forked_context_id(&fork, &no_context), None);
}

/// I3: `run-workflow` takes the heartbeat flags without its own parser refusing them.
#[test]
fn run_workflow_accepts_the_heartbeat_flags() {
    let raw: Vec<String> = ["wf", "--input", "in.md", "--no-heartbeat"]
        .iter()
        .map(|arg| arg.to_string())
        .collect();
    assert!(super::parse_run_workflow_args(&raw).is_err());
    let (workflow_id, ..) =
        super::parse_run_workflow_args(&heartbeat::strip_heartbeat_flags(&raw)).unwrap();
    assert_eq!(workflow_id, "wf");
    assert_eq!(heartbeat::heartbeat_interval(&raw, None), Ok(None));
}

/// Stands in for the ACP backend at the board seam: a node turn registers on the board
/// under the key its `TurnMeta` names, with one open tool, and runs 90 virtual seconds.
struct BoardRegisteringBackend {
    board: Arc<bridge_core::turn_liveness::TurnLivenessBoard>,
    staged: std::sync::Mutex<Option<bridge_core::turn_liveness::TurnLivenessRequestV1>>,
}

struct NodeTurnProbe(bridge_core::turn_liveness::TurnLivenessTracker);

impl bridge_core::turn_liveness::TurnLivenessProbeV1 for NodeTurnProbe {
    fn snapshot(&self) -> bridge_core::turn_liveness::TurnLivenessSnapshotV1 {
        self.0.snapshot(60_000, "codex")
    }
}

#[async_trait::async_trait]
impl bridge_core::ports::AgentBackend for BoardRegisteringBackend {
    async fn prompt(
        &self,
        _session: &bridge_core::ids::SessionId,
        _parts: Vec<bridge_core::domain::Part>,
    ) -> Result<bridge_core::ports::BackendStream, BridgeError> {
        use bridge_core::turn_liveness::{
            resolve_turn_liveness_v1, ToolCallPhaseV1, ToolObservationV1, TurnActivityV1,
            TurnLivenessTracker,
        };
        let request = self.staged.lock().unwrap().take().unwrap_or_default();
        let mut tracker = TurnLivenessTracker::new(resolve_turn_liveness_v1(&request, None));
        tracker.observe(
            5_000,
            TurnActivityV1::Tool(ToolObservationV1 {
                raw_id: "call-1",
                status: Some(ToolCallPhaseV1::InProgress),
                title: Some("cargo test"),
                kind: Some("execute"),
            }),
        );
        let registration = request.observer_key.map(|key| {
            self.board
                .register(key, "turn-node", Arc::new(NodeTurnProbe(tracker)))
        });
        let turn = futures::stream::once(async move {
            let _registration = registration;
            tokio::time::sleep(Duration::from_secs(90)).await;
        });
        Ok(Box::pin(futures::StreamExt::flat_map(turn, |()| {
            futures::stream::iter(vec![
                Ok(bridge_core::ports::Update::Text("OK".into())),
                Ok(bridge_core::ports::Update::Done {
                    stop_reason: "end_turn".into(),
                    prefix_attestation: Default::default(),
                }),
            ])
        })))
    }

    async fn cancel(&self, _session: &bridge_core::ids::SessionId) -> Result<(), BridgeError> {
        Ok(())
    }

    async fn configure_turn(
        &self,
        _session: &bridge_core::ids::SessionId,
        meta: bridge_core::permission::TurnMeta,
    ) {
        *self.staged.lock().unwrap() = Some(meta.liveness);
    }
}

struct BoardRegisteringRegistry {
    backend: Arc<BoardRegisteringBackend>,
}

#[async_trait::async_trait]
impl bridge_core::ports::AgentRegistry for BoardRegisteringRegistry {
    async fn resolve(
        &self,
        _id: &bridge_core::ids::AgentId,
    ) -> Result<bridge_core::ports::Resolved, BridgeError> {
        Ok(bridge_core::ports::Resolved {
            entry: Arc::new(acp_entry("codex")),
            backend: self.backend.clone(),
            lease: Box::new(ReviewTelemetryLease),
        })
    }

    fn default_id(&self) -> bridge_core::ids::AgentId {
        bridge_core::ids::AgentId::parse("codex").unwrap()
    }

    async fn apply(
        &self,
        _snapshot: bridge_core::domain::RegistrySnapshot,
    ) -> Result<(), BridgeError> {
        Ok(())
    }

    fn list(&self) -> Vec<bridge_core::ids::AgentId> {
        vec![self.default_id()]
    }
}

#[derive(Clone, Default)]
struct CapturedStderr(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for CapturedStderr {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// I3: a local workflow, whose execution and attempt ids differ, registers its node turns
/// under the execution id (nothing is under the attempt id), and the in-process heartbeat
/// prints the turn's details.
#[tokio::test(start_paused = true)]
async fn a_local_workflow_registers_under_its_execution_id_and_beats_in_detail() {
    use futures::StreamExt;
    let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
    assert_ne!(identity.execution_id.as_str(), identity.attempt_id.as_str());
    let board = Arc::new(bridge_core::turn_liveness::TurnLivenessBoard::default());
    let executor =
        bridge_workflow::executor::WorkflowExecutor::new(Arc::new(BoardRegisteringRegistry {
            backend: Arc::new(BoardRegisteringBackend {
                board: board.clone(),
                staged: std::sync::Mutex::new(None),
            }),
        }));
    let graph = Arc::new(bridge_workflow::graph::WorkflowGraph {
        id: bridge_core::ids::WorkflowId::parse("review").unwrap(),
        nodes: vec![bridge_workflow::graph::WorkflowNode {
            model: None,
            effort: None,
            mode: None,
            id: bridge_core::ids::NodeId::parse("only").unwrap(),
            agent: bridge_core::ids::AgentId::parse("codex").unwrap(),
            prompt_template: "{{input}}".into(),
            inputs: vec![],
            retry: None,
            harvest_sanitization: None,
        }],
        panel: None,
        controls: None,
    });
    let observer_key = super::local_workflow_observer_key(&identity);
    assert_eq!(observer_key, identity.execution_id.as_str());
    let stream = executor.run_with_context(
        graph,
        "go".into(),
        identity.run_id().to_string(),
        tokio_util::sync::CancellationToken::new(),
        bridge_workflow::executor::WorkflowRunContext {
            observer_key: Some(observer_key.clone()),
            ..bridge_workflow::executor::WorkflowRunContext::default()
        },
    );
    let stderr = CapturedStderr::default();
    let beat = heartbeat::run_heartbeat(
        Duration::from_secs(60),
        heartbeat::board_poller(board.clone(), observer_key.clone()),
        None,
        stderr.clone(),
    );
    let during = async {
        tokio::time::sleep(Duration::from_secs(30)).await;
        (
            board.snapshot(&observer_key).len(),
            board.snapshot(identity.attempt_id.as_str()).len(),
        )
    };

    let (events, during) = tokio::select! {
        ran = async { tokio::join!(stream.collect::<Vec<_>>(), during) } => ran,
        _ = beat => unreachable!("the heartbeat never ends on its own"),
    };

    assert!(events.iter().all(Result::is_ok), "{events:?}");
    assert_eq!(during, (1, 0), "registered under the execution id only");
    assert_eq!(board.turn_count(), 0, "the finished turn left the board");
    let lines = String::from_utf8(stderr.0.lock().unwrap().clone()).unwrap();
    assert_eq!(
        lines,
        "[heartbeat] elapsed=1m00s turns=1 agent=codex last_activity=55s \
             open_tool=\"cargo test\" tool_kind=execute tool_age=55s silence=off\n"
    );
}

#[test]
fn parse_run_workflow_args_session_cwd() {
    let args: Vec<String> = ["wf", "--input", "in.md", "--session-cwd", "/work/repo"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let (id, input, _out, _cfg, scwd, serve, _url, context, strict_brief, silence) =
        super::parse_run_workflow_args(&args).unwrap();
    assert_eq!(id, "wf");
    assert_eq!(input, std::path::PathBuf::from("in.md"));
    assert_eq!(scwd.as_deref(), Some("/work/repo"));
    assert!(!serve);
    assert!(context.is_none());
    assert!(!strict_brief);
    assert!(silence.is_none(), "an absent --silence-cutoff inherits");
}

#[test]
fn parse_run_workflow_args_no_session_cwd_is_none() {
    let args: Vec<String> = ["wf", "--input", "in.md"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let (_id, _input, _out, _cfg, scwd, _serve, _url, _context, _strict_brief, _silence) =
        super::parse_run_workflow_args(&args).unwrap();
    assert!(scwd.is_none());
}

#[test]
fn parse_run_workflow_args_strict_brief_flag() {
    let args: Vec<String> = ["wf", "--input", "in.md", "--strict-brief"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let (_id, _input, _out, _cfg, _scwd, _serve, _url, _context, strict_brief, _silence) =
        super::parse_run_workflow_args(&args).unwrap();
    assert!(strict_brief);
}

#[test]
fn run_workflow_context_requires_serve() {
    let args: Vec<String> = ["wf", "--input", "in.md", "--context", "C"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let err = super::parse_run_workflow_args(&args)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("--context requires --serve"),
        "unexpected error: {err}"
    );
}

#[test]
fn run_workflow_url_requires_serve() {
    let args: Vec<String> = ["wf", "--input", "in.md", "--url", "http://127.0.0.1:9090"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let err = super::parse_run_workflow_args(&args)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("--url requires --serve"),
        "unexpected error: {err}"
    );
}

#[test]
fn run_workflow_config_rejected_with_serve() {
    let args: Vec<String> = [
        "--serve",
        "--context",
        "C",
        "--config",
        "local.toml",
        "wf",
        "--input",
        "in.md",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let err = super::parse_run_workflow_args(&args)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("--config cannot be used with --serve"),
        "unexpected error: {err}"
    );
}

#[test]
fn run_workflow_serve_flags_before_workflow_id() {
    let args: Vec<String> = ["--serve", "--context", "C", "wf", "--input", "in.md"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let (id, input, _out, _cfg, scwd, serve, url, context, strict_brief, silence) =
        super::parse_run_workflow_args(&args).unwrap();
    assert_eq!(id, "wf");
    assert_eq!(input, std::path::PathBuf::from("in.md"));
    assert!(scwd.is_none());
    assert!(serve);
    assert_eq!(url, "http://127.0.0.1:8080");
    assert_eq!(context.as_deref(), Some("C"));
    assert!(!strict_brief);
    assert!(silence.is_none());
}

#[test]
fn run_workflow_serve_requires_context() {
    let args: Vec<String> = ["--serve", "wf", "--input", "in.md"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let err = super::parse_run_workflow_args(&args)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("--serve requires --context"),
        "unexpected error: {err}"
    );
}

/// Activity liveness I2a: `--silence-cutoff` goes through the shared checked parser. 30 days
/// is accepted; 30 days + 1 s and `u64::MAX` are refused; `off` (and `0`) is an explicit off,
/// never an absent flag.
#[test]
fn run_workflow_silence_cutoff_flag_goes_through_the_shared_checked_parser() {
    use bridge_core::turn_liveness::LivenessOverrideV1;
    let parse = |value: &str| {
        let args: Vec<String> = ["wf", "--input", "in.md", "--silence-cutoff", value]
            .iter()
            .map(|s| s.to_string())
            .collect();
        super::parse_run_workflow_args(&args)
            .map(|parsed| parsed.9)
            .map_err(|error| error.to_string())
    };
    assert_eq!(parse("900"), Ok(Some(LivenessOverrideV1::Ms(900_000))));
    assert_eq!(
        parse("2592000"),
        Ok(Some(LivenessOverrideV1::Ms(2_592_000_000))),
        "30 days is the longest accepted duration"
    );
    assert_eq!(parse("off"), Ok(Some(LivenessOverrideV1::Off)));
    assert_eq!(parse("0"), Ok(Some(LivenessOverrideV1::Off)));
    let max = u64::MAX.to_string();
    for refused in [
        "2592001",
        max.as_str(),
        "18446744073709551616",
        "-1",
        "30m",
        "OFF",
        "",
    ] {
        let Err(error) = parse(refused) else {
            panic!("--silence-cutoff {refused:?} must be refused");
        };
        assert!(error.contains("--silence-cutoff"), "{refused:?}: {error}");
    }
    let missing: Vec<String> = ["wf", "--input", "in.md", "--silence-cutoff"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    assert!(super::parse_run_workflow_args(&missing)
        .unwrap_err()
        .to_string()
        .contains("--silence-cutoff requires a value"));
}

/// A served workflow takes its controls from the server's config; the flag would be ignored.
#[test]
fn run_workflow_silence_cutoff_is_refused_with_serve() {
    let args: Vec<String> = [
        "--serve",
        "--context",
        "C",
        "wf",
        "--input",
        "in.md",
        "--silence-cutoff",
        "900",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let err = super::parse_run_workflow_args(&args)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("--silence-cutoff cannot be used with --serve"),
        "unexpected error: {err}"
    );
}

/// Drive `run_workflow_serve_client` against a wiremock `serve` that returns
/// a completed SSE stream, and capture the request it POSTs. Returns
/// `(authorization_present, a2a_version_header, body)`.
async fn capture_streaming_request(
    context: &str,
    session_cwd: Option<&str>,
) -> (bool, Option<String>, serde_json::Value) {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(stream_response_sse(terminal_update(
                    a2a::TaskState::Completed,
                ))),
        )
        .mount(&server)
        .await;
    let identity = bridge_core::ids::AttemptIdentity::initial().unwrap();
    super::run_workflow_serve_client(
        "wf",
        "hello",
        None,
        &server.uri(),
        context,
        session_cwd,
        &identity,
        None,
    )
    .await
    .unwrap();
    let reqs = server.received_requests().await.unwrap();
    let req = &reqs[0];
    let auth_present = req.headers.get("authorization").is_some();
    let version = req
        .headers
        .get("a2a-version")
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
    (auth_present, version, body)
}

#[tokio::test]
async fn serve_client_builds_streaming_message() {
    let (auth_present, version, body) = capture_streaming_request("C", Some("/work/repo")).await;
    // Headers: A2A-Version present, Authorization ABSENT (loopback).
    assert_eq!(version.as_deref(), Some("1.0"), "A2A-Version header");
    assert!(!auth_present, "loopback must send no Authorization header");
    // Envelope + message shape (G-C1 allowed delta).
    assert_eq!(body["method"], a2a::methods::SEND_STREAMING_MESSAGE);
    let message = &body["params"]["message"];
    assert_eq!(message["contextId"], "C");
    assert!(
        message["taskId"].as_str().is_some_and(|s| !s.is_empty()),
        "taskId missing from {body}"
    );
    assert_eq!(message["metadata"]["a2a-bridge.skill"], "wf");
    assert_eq!(message["metadata"]["a2a-bridge.cwd"], "/work/repo");
    assert_eq!(message["parts"][0]["text"], "hello");
    // Allowed-delta additions: messageId + role "ROLE_USER".
    assert!(
        message["messageId"].as_str().is_some_and(|s| !s.is_empty()),
        "messageId missing from {message}"
    );
    assert_eq!(message["role"], "ROLE_USER");
    // parts[0] loses `kind: text` (server is lenient).
    assert!(
        message["parts"][0].get("kind").is_none(),
        "parts[0].kind must be absent, got {message}"
    );
}

#[tokio::test]
async fn serve_client_requests_have_distinct_task_ids() {
    let (_a, _v, first) = capture_streaming_request("C", None).await;
    let (_a2, _v2, second) = capture_streaming_request("C", None).await;
    assert_ne!(
        first["params"]["message"]["taskId"],
        second["params"]["message"]["taskId"]
    );
}

fn stream_response_sse(resp: a2a::StreamResponse) -> String {
    format!("data: {}\n\n", serde_json::to_string(&resp).unwrap())
}

fn artifact_update(text: &str) -> a2a::StreamResponse {
    a2a::StreamResponse::ArtifactUpdate(a2a::TaskArtifactUpdateEvent {
        task_id: "task-1".to_string(),
        context_id: "C".to_string(),
        artifact: a2a::Artifact {
            artifact_id: a2a::new_artifact_id(),
            name: Some("output".to_string()),
            description: None,
            parts: vec![a2a::Part::text(text)],
            metadata: None,
            extensions: None,
        },
        append: None,
        last_chunk: Some(true),
        metadata: None,
    })
}

fn terminal_update(state: a2a::TaskState) -> a2a::StreamResponse {
    a2a::StreamResponse::StatusUpdate(a2a::TaskStatusUpdateEvent {
        task_id: "task-1".to_string(),
        context_id: "C".to_string(),
        status: a2a::TaskStatus {
            state,
            message: None,
            timestamp: None,
        },
        metadata: None,
    })
}

async fn run_workflow_with_fake_serve(
    body: String,
) -> Result<(String, Result<(), String>), BoxError> {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.md");
    let out = dir.path().join("out.md");
    std::fs::write(
        &input,
        "---\ntask-type: freeform\n---\nCustom workflow brief\n",
    )
    .unwrap();
    let args: Vec<String> = vec![
        "--serve".into(),
        "--url".into(),
        server.uri(),
        "--context".into(),
        "C".into(),
        "wf".into(),
        "--input".into(),
        input.to_string_lossy().to_string(),
        "--out".into(),
        out.to_string_lossy().to_string(),
    ];
    let result = super::run_workflow_cmd(&args)
        .await
        .map_err(|err| err.to_string());
    let output = std::fs::read_to_string(out).unwrap_or_default();
    Ok((output, result))
}

#[tokio::test]
async fn run_workflow_serve_completed_writes_artifact_and_exits_zero() {
    let body = format!(
        "{}{}",
        stream_response_sse(artifact_update("done")),
        stream_response_sse(terminal_update(a2a::TaskState::Completed))
    );
    let (output, result) = run_workflow_with_fake_serve(body).await.unwrap();
    assert!(result.is_ok(), "unexpected error: {result:?}");
    assert_eq!(output, "done");
}

#[tokio::test]
async fn run_workflow_serve_failed_terminal_is_nonzero() {
    let body = stream_response_sse(terminal_update(a2a::TaskState::Failed));
    let (_output, result) = run_workflow_with_fake_serve(body).await.unwrap();
    assert!(result.is_err());
}

#[tokio::test]
async fn run_workflow_serve_canceled_terminal_is_nonzero() {
    let body = stream_response_sse(terminal_update(a2a::TaskState::Canceled));
    let (_output, result) = run_workflow_with_fake_serve(body).await.unwrap();
    assert!(result.is_err());
}

#[tokio::test]
async fn run_workflow_serve_jsonrpc_error_is_nonzero_without_sse_parse() {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .insert_header("content-type", "application/json")
                .set_body_json(serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "error": {
                        "code": -32000,
                        "message": "HandleBusy"
                    }
                })),
        )
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.md");
    std::fs::write(
        &input,
        "---\ntask-type: freeform\n---\nCustom workflow brief\n",
    )
    .unwrap();
    let args: Vec<String> = vec![
        "--serve".into(),
        "--url".into(),
        server.uri(),
        "--context".into(),
        "C".into(),
        "wf".into(),
        "--input".into(),
        input.to_string_lossy().to_string(),
    ];
    let err = super::run_workflow_cmd(&args)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("HandleBusy"), "unexpected error: {err}");
}

// ---- T-C3: run-workflow --serve terminal/artifact/frame characterization ----

/// A `StatusUpdate(Completed)` that still carries a `message` — under the
/// CLI's `message.is_none()` gate this is NOT terminal.
fn completed_with_message(text: &str) -> a2a::StreamResponse {
    a2a::StreamResponse::StatusUpdate(a2a::TaskStatusUpdateEvent {
        task_id: "task-1".to_string(),
        context_id: "C".to_string(),
        status: a2a::TaskStatus {
            state: a2a::TaskState::Completed,
            message: Some(a2a::Message::new(
                a2a::Role::User,
                vec![a2a::Part::text(text)],
            )),
            timestamp: None,
        },
        metadata: None,
    })
}

#[tokio::test]
async fn run_workflow_serve_concatenates_artifacts_in_arrival_order() {
    // (a) "A" + "B" + Completed → output "AB".
    let body = format!(
        "{}{}{}",
        stream_response_sse(artifact_update("A")),
        stream_response_sse(artifact_update("B")),
        stream_response_sse(terminal_update(a2a::TaskState::Completed)),
    );
    let (output, result) = run_workflow_with_fake_serve(body).await.unwrap();
    assert!(result.is_ok(), "unexpected error: {result:?}");
    assert_eq!(output, "AB");
}

#[tokio::test]
async fn run_workflow_serve_artifact_then_eof_without_terminal_errors() {
    // (b) artifact + EOF with no terminal status → hard error.
    let body = stream_response_sse(artifact_update("partial"));
    let (_output, result) = run_workflow_with_fake_serve(body).await.unwrap();
    let err = result.unwrap_err();
    assert!(
        err.contains("stream ended without terminal status"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn run_workflow_serve_completed_with_message_is_not_terminal() {
    // (c) Completed WITH a message → not terminal (message.is_none() gate),
    // so the stream ends without a recorded terminal status — same as (b).
    let body = stream_response_sse(completed_with_message("still working"));
    let (_output, result) = run_workflow_with_fake_serve(body).await.unwrap();
    let err = result.unwrap_err();
    assert!(
        err.contains("stream ended without terminal status"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn run_workflow_serve_bad_frame_is_hard_error() {
    // (d) undecodable SSE `data:` payload → hard error, preserved verbatim.
    let body = "data: this is not valid json\n\n".to_string();
    let (_output, result) = run_workflow_with_fake_serve(body).await.unwrap();
    let err = result.unwrap_err();
    assert!(
        err.contains("bad SSE data frame"),
        "unexpected error: {err}"
    );
}

// ---- §6#2: `task watch --from` transport (Last-Event-ID + typed method) ----

async fn task_watch_capture(id: &str, from: Option<i64>) -> serde_json::Value {
    let server = wiremock::MockServer::start().await;
    // One SSE event carrying an `id:` line so the resume path is exercised.
    let frame = format!(
        "id: 7\ndata: {}\n\n",
        serde_json::to_string(&terminal_update(a2a::TaskState::Completed)).unwrap()
    );
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(frame),
        )
        .mount(&server)
        .await;
    super::task_watch_cmd(&server.uri(), id, from)
        .await
        .unwrap();
    let reqs = server.received_requests().await.unwrap();
    let req = &reqs[0];
    let last_event_id = req
        .headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
    serde_json::json!({
        "last_event_id": last_event_id,
        "method": body["method"],
        "params": body["params"],
    })
}

#[tokio::test]
async fn task_watch_sends_last_event_id_when_from_set() {
    let captured = task_watch_capture("task-1", Some(7)).await;
    assert_eq!(
        captured["last_event_id"], "7",
        "Last-Event-ID must be sent when --from is set"
    );
    // Uses the typed method constant, not a hardcoded "SubscribeToTask".
    assert_eq!(captured["method"], a2a::methods::SUBSCRIBE_TO_TASK);
    assert_eq!(captured["params"]["id"], "task-1");
}

#[tokio::test]
async fn task_watch_omits_last_event_id_without_from() {
    let captured = task_watch_capture("task-1", None).await;
    assert!(
        captured["last_event_id"].is_null(),
        "Last-Event-ID must be absent without --from, got {captured}"
    );
}

#[test]
fn models_match_filters_values_preserving_probe_shape() {
    use bridge_core::catalog::AgentCaps;
    let args: Vec<_> = [
        "--agent", "opencode", "--match", "GO/KIMI", "--match", "deepseek", "--json",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let parsed = parse_models_args(&args).unwrap();
    assert_eq!(parsed.matches, ["GO/KIMI", "deepseek"]);
    assert!(parse_models_args(&["--match".into()]).is_err());
    let mut report = catalog_probe::CatalogProbeReport {
        catalog: Default::default(),
        failures: Default::default(),
    };
    report.catalog.insert(
        "opencode".into(),
        AgentCaps {
            current_model: Some("other".into()),
            models: vec![
                "opencode-go/kimi-k3".into(),
                "opencode-go/deepseek-v4-pro".into(),
                "other".into(),
            ],
            model_configurable: true,
            effort_levels: vec!["high".into()],
            modes: vec!["code".into()],
            current_mode: Some("code".into()),
            fork: false,
        },
    );
    let entries = vec![("opencode".into(), acp_entry("opencode"))];
    let all = catalog_report_to_json(&entries, &report, &[]);
    let matched = catalog_report_to_json(&entries, &report, &parsed.matches);
    assert_eq!(
        matched["opencode"]["models"],
        serde_json::json!(["opencode-go/kimi-k3", "opencode-go/deepseek-v4-pro"])
    );
    let empty = catalog_report_to_json(&entries, &report, &["no-match".into()]);
    assert_eq!(empty["opencode"]["models"], serde_json::json!([]));
    for key in [
        "current",
        "model_configurable",
        "effort",
        "modes",
        "current_mode",
    ] {
        assert_eq!(empty["opencode"][key], all["opencode"][key]);
        assert_eq!(matched["opencode"][key], all["opencode"][key]);
    }
    filter_catalog_models(&mut report.catalog, &parsed.matches);
    assert_eq!(report.catalog["opencode"].models.len(), 2);
    filter_catalog_models(&mut report.catalog, &["absent".into()]);
    assert!(report.catalog["opencode"].models.is_empty());
    assert!(
        report.failures.is_empty(),
        "no match is still an available probe"
    );
}

// ---- T10: `models` subcommand arg-parsing ----

#[test]
fn parse_models_args_flags() {
    let args: Vec<String> = ["--agent", "codex", "--json"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let parsed = super::parse_models_args(&args).unwrap();
    assert_eq!(parsed.agent.as_deref(), Some("codex"));
    assert!(parsed.json && parsed.config.is_none());
}

#[test]
fn parse_models_args_config_and_defaults() {
    let args: Vec<String> = ["--config", "x.toml"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let parsed = super::parse_models_args(&args).unwrap();
    assert_eq!(parsed.config.as_deref(), Some("x.toml"));
    assert!(!parsed.json && parsed.agent.is_none());
}

#[test]
fn parse_models_args_rejects_unknown_flag() {
    let args = vec!["--bogus".to_string()];
    assert!(super::parse_models_args(&args).is_err());
}

#[test]
fn implement_input_arg_parse() {
    let a: Vec<String> = [
        "--input",
        "task.md",
        "--repo",
        "/src/repo",
        "--base-ref",
        "main",
        "--config",
        "c.toml",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let p = super::parse_implement_args(&a).unwrap();
    match p.mode {
        ImplementMode::Fresh {
            input,
            repo,
            base_ref,
            workflow,
        } => {
            assert_eq!(input, "task.md");
            assert_eq!(repo, std::path::PathBuf::from("/src/repo"));
            assert_eq!(base_ref.as_deref(), Some("main"));
            assert_eq!(workflow, "implement-edit");
        }
        ImplementMode::Resume { .. } => panic!("expected Fresh"),
    }
    assert_eq!(p.config, std::path::PathBuf::from("c.toml"));
    assert_eq!(p.depth, None);
    assert!(!p.strict_brief);

    let stdin = super::parse_implement_args(&[
        "--input".into(),
        "-".into(),
        "--repo".into(),
        "/src/repo".into(),
    ])
    .unwrap();
    match stdin.mode {
        ImplementMode::Fresh { input, .. } => assert_eq!(input, "-"),
        ImplementMode::Resume { .. } => panic!("expected Fresh"),
    }

    assert!(super::parse_implement_args(&[
        "legacy positional task".into(),
        "--repo".into(),
        "/src/repo".into(),
    ])
    .is_err());
}

#[test]
fn parse_implement_args_strict_brief_flag() {
    let parsed = super::parse_implement_args(&[
        "--input".into(),
        "task.md".into(),
        "--repo".into(),
        "/r".into(),
        "--strict-brief".into(),
    ])
    .unwrap();
    assert!(parsed.strict_brief);
}

#[test]
fn parse_implement_args_requires_input_and_repo() {
    // --repo alone is missing --input.
    assert!(super::parse_implement_args(&["--repo".into(), "/r".into()]).is_err());
    // --input present but no --repo.
    assert!(super::parse_implement_args(&["--input".into(), "task.md".into()]).is_err());
}

#[test]
fn parse_implement_fresh_and_resume() {
    let fresh = super::parse_implement_args(&[
        "--input".into(),
        "task.md".into(),
        "--repo".into(),
        "/r".into(),
        "--config".into(),
        "/c.toml".into(),
    ])
    .unwrap();
    match fresh.mode {
        ImplementMode::Fresh { input, repo, .. } => {
            assert_eq!(input, "task.md");
            assert_eq!(repo, std::path::PathBuf::from("/r"));
        }
        ImplementMode::Resume { .. } => panic!("expected Fresh"),
    }
    assert_eq!(fresh.config, std::path::PathBuf::from("/c.toml"));
    assert_eq!(fresh.depth, None);
    assert!(!fresh.strict_brief);

    let res = super::parse_implement_args(&["--resume".into(), "impl-1-ab".into()]).unwrap();
    match res.mode {
        ImplementMode::Resume { resume_id } => assert_eq!(resume_id, "impl-1-ab"),
        ImplementMode::Fresh { .. } => panic!("expected Resume"),
    }
    assert_eq!(res.depth, None);
}

#[test]
fn parse_implement_resume_rejects_repo() {
    assert!(super::parse_implement_args(&[
        "--resume".into(),
        "x".into(),
        "--repo".into(),
        "/r".into()
    ])
    .is_err());
    assert!(super::parse_implement_args(&["--input".into(), "task.md".into()]).is_err());
}

#[test]
fn implement_input_writes_body_sans_frontmatter() {
    let raw = valid_implement_task_spec();
    let spec = bridge_core::task_spec::validate_input(raw).unwrap();
    let root = temp_task_spec_path("implement-body");
    std::fs::create_dir_all(root.join(".git")).unwrap();
    super::write_implement_task_file(&root, &spec).unwrap();

    let written = std::fs::read_to_string(root.join(".git").join("A2A_TASK.md")).unwrap();
    assert_eq!(written, bridge_core::task_spec::body(&spec));
    assert!(written.starts_with("# Add task-spec CLI"));
    assert!(!written.contains("task-type: implement"));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn review_sizing_diff_args_force_rename_detection() {
    let args = super::review_sizing_diff_args("base", "head");
    assert!(args.iter().any(|a| a == "--find-renames"));
    assert!(args.iter().any(|a| a == "core.quotePath=false"));
    assert!(args.iter().any(|a| a == "core.fsmonitor=false"));
    assert_eq!(args.last().map(String::as_str), Some("base..head"));
}

#[test]
fn parse_implement_depth_flag() {
    let a = review::Depth::parse_flag("light").unwrap();
    assert_eq!(a, review::Depth::Forced(review::Tier::Light));
    assert_eq!(
        review::Depth::parse_flag("standard").unwrap(),
        review::Depth::Forced(review::Tier::Standard)
    );
    assert_eq!(
        review::Depth::parse_flag("thorough").unwrap(),
        review::Depth::Forced(review::Tier::Thorough)
    );
    assert_eq!(
        review::Depth::parse_flag("auto").unwrap(),
        review::Depth::Auto
    );
    assert!(review::Depth::parse_flag("bogus").is_err());
}

#[test]
fn parse_implement_args_threads_depth_thorough() {
    // Integration: --depth thorough flows through the arg parser to Some(Forced(Thorough)).
    let a: Vec<String> = ["--input", "task.md", "--repo", "/r", "--depth", "thorough"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let p = super::parse_implement_args(&a).unwrap();
    assert_eq!(p.depth, Some(review::Depth::Forced(review::Tier::Thorough)));
    // an unknown --depth value is rejected.
    let bad: Vec<String> = ["--input", "task.md", "--repo", "/r", "--depth", "bogus"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    assert!(super::parse_implement_args(&bad).is_err());
}

#[test]
fn parse_implement_args_lang_flag() {
    let a = |extra: &[&str]| -> Vec<String> {
        let mut v = vec![
            "--input".to_string(),
            "task.md".to_string(),
            "--repo".to_string(),
            "/r".to_string(),
        ];
        v.extend(extra.iter().map(|s| s.to_string()));
        v
    };
    let p = super::parse_implement_args(&a(&["--lang", "go"])).unwrap();
    assert_eq!(p.lang, LangArg::Explicit("go".into()));
    let p = super::parse_implement_args(&a(&["--lang", "none"])).unwrap();
    assert_eq!(p.lang, LangArg::None);
    let p = super::parse_implement_args(&a(&[])).unwrap();
    assert_eq!(p.lang, LangArg::Auto);
    // --resume must NOT accept --lang (leaves it erroring on unknown flags)
    assert!(super::parse_implement_args(&[
        "--resume".into(),
        "x".into(),
        "--lang".into(),
        "go".into(),
    ])
    .is_err());
}

#[test]
fn select_profile_explicit_go_finds_profile() {
    let toml = r#"
default = "a"
[server]
addr = "127.0.0.1:8080"
[[agents]]
id = "a"
cmd = "codex-acp"
[[languages]]
id = "go"
fetch = "go mod download"
warm_cache = "a2a-impl-lsp-cache-go"
dep_cache_path = "/gopath"
verify_cache_path = "/cache"
[[languages.verify]]
name = "build"
cmd = "go build ./..."
"#;
    let cfg = config::RegistryConfig::parse(toml).expect("parses");
    let p = super::select_profile(
        &cfg,
        &LangArg::Explicit("go".into()),
        std::path::Path::new("/"),
    )
    .expect("ok");
    assert!(p.is_some());
    assert_eq!(p.unwrap().id, "go");
}

#[test]
fn select_profile_explicit_bogus_errors() {
    let toml = r#"
default = "a"
[server]
addr = "127.0.0.1:8080"
[[agents]]
id = "a"
cmd = "codex-acp"
[[languages]]
id = "rust"
fetch = "cargo fetch --locked"
warm_cache = "a2a-impl-lsp-cache"
dep_cache_path = "/cargo"
verify_cache_path = "/cache"
[[languages.verify]]
name = "build"
cmd = "cargo build --locked"
"#;
    let cfg = config::RegistryConfig::parse(toml).expect("parses");
    let result = super::select_profile(
        &cfg,
        &LangArg::Explicit("bogus".into()),
        std::path::Path::new("/"),
    );
    assert!(result.is_err(), "bogus id must error");
}

#[test]
fn select_profile_none_returns_option_none() {
    let toml = r#"
default = "a"
[server]
addr = "127.0.0.1:8080"
[[agents]]
id = "a"
cmd = "codex-acp"
[[languages]]
id = "rust"
fetch = "cargo fetch --locked"
warm_cache = "a2a-impl-lsp-cache"
dep_cache_path = "/cargo"
verify_cache_path = "/cache"
[[languages.verify]]
name = "build"
cmd = "cargo build --locked"
"#;
    let cfg = config::RegistryConfig::parse(toml).expect("parses");
    let result =
        super::select_profile(&cfg, &LangArg::None, std::path::Path::new("/")).expect("ok");
    assert!(result.is_none());
}

#[test]
fn select_profile_auto_detects_rust_from_cargo_toml() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
    let toml = r#"
default = "a"
[server]
addr = "127.0.0.1:8080"
[[agents]]
id = "a"
cmd = "codex-acp"
[[languages]]
id = "rust"
fetch = "cargo fetch --locked"
warm_cache = "a2a-impl-lsp-cache"
dep_cache_path = "/cargo"
verify_cache_path = "/cache"
[[languages.verify]]
name = "build"
cmd = "cargo build --locked"
"#;
    let cfg = config::RegistryConfig::parse(toml).expect("parses");
    let result = super::select_profile(&cfg, &LangArg::Auto, dir.path()).expect("ok");
    assert!(result.is_some());
    assert_eq!(result.unwrap().id, "rust");
}

#[test]
fn select_profile_auto_empty_dir_errors() {
    let dir = tempfile::tempdir().unwrap();
    let toml = r#"
default = "a"
[server]
addr = "127.0.0.1:8080"
[[agents]]
id = "a"
cmd = "codex-acp"
[[languages]]
id = "rust"
fetch = "cargo fetch --locked"
warm_cache = "a2a-impl-lsp-cache"
dep_cache_path = "/cargo"
verify_cache_path = "/cache"
[[languages.verify]]
name = "build"
cmd = "cargo build --locked"
"#;
    let cfg = config::RegistryConfig::parse(toml).expect("parses");
    let result = super::select_profile(&cfg, &LangArg::Auto, dir.path());
    assert!(
        result.is_err(),
        "empty dir (no language markers) must error"
    );
}

#[test]
fn resume_depth_precedence() {
    use review::{Depth, Tier};

    assert_eq!(
        super::resolve_resume_depth(None, Some("thorough")),
        Depth::Forced(Tier::Thorough)
    );
    assert_eq!(super::resolve_resume_depth(None, None), Depth::Auto);
    assert_eq!(
        super::resolve_resume_depth(Some(Depth::Auto), Some("thorough")),
        Depth::Auto
    );
    assert_eq!(
        super::resolve_resume_depth(Some(Depth::Forced(Tier::Light)), Some("thorough")),
        Depth::Forced(Tier::Light)
    );
}

// R11: the example containerized config (the `impl` ContainerRw agent + the implement-edit workflow)
// parses, the workflow loads, into_snapshot succeeds, and Registry::new validates it — Docker-free.
#[test]
fn containerized_config_validates_with_implement_edit() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let raw = std::fs::read_to_string(root.join("examples/a2a-bridge.containerized.toml")).unwrap();
    let cfg = config::RegistryConfig::parse(&raw).unwrap();
    let wf = cfg.load_workflows(&root.join("examples")).unwrap();
    assert!(
        wf.contains_key(&bridge_core::ids::WorkflowId::parse("implement-edit").unwrap()),
        "implement-edit workflow loads"
    );
    assert!(
        wf.contains_key(&bridge_core::ids::WorkflowId::parse("implement-fix").unwrap()),
        "implement-fix workflow loads"
    );
    let snap = cfg.into_snapshot().unwrap();
    // Registry::new validates the snapshot WITHOUT spawning (lazy), so the real make_spawn_fn is never
    // called here — reuse it to avoid hand-rolling a typed no-op SpawnFn.
    let policy: std::sync::Arc<dyn bridge_core::ports::PolicyEngine> =
        std::sync::Arc::new(AutoPolicy);
    let run = bridge_core::run_identity::RunHandle {
        instance_id: "t".into(),
        host: "h".into(),
        lease: "/l/t.lock".into(),
        start: "0".into(),
    };
    let spawn = super::make_spawn_fn(
        policy,
        root.join("examples/a2a-bridge.containerized.toml"),
        run,
        None,
        120_000,
        None,
        None,
    );
    bridge_registry::registry::Registry::new_bound_observed(snap, spawn)
        .expect("containerized config (incl. the impl container_rw agent) validates");
}

#[test]
fn depth_from_forced_str_maps_all_cases() {
    assert_eq!(
        review::Depth::from_forced_str(Some("light")),
        review::Depth::Forced(review::Tier::Light)
    );
    assert_eq!(
        review::Depth::from_forced_str(Some("standard")),
        review::Depth::Forced(review::Tier::Standard)
    );
    assert_eq!(
        review::Depth::from_forced_str(Some("thorough")),
        review::Depth::Forced(review::Tier::Thorough)
    );
    assert_eq!(review::Depth::from_forced_str(None), review::Depth::Auto);
    assert_eq!(
        review::Depth::from_forced_str(Some("bogus")),
        review::Depth::Auto
    );
}

#[test]
fn reviewer_prompts_carry_line_by_line_and_git_archaeology() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../prompts");
    let reviewers = [
        "review-sol-risk.md",
        "review-implement.md",
        "review-implement-refine.md",
        "review-correctness.md",
        "review-architecture.md",
        "spec-review-rigor.md",
        "spec-review-rigor-refine.md",
        "spec-review-soundness.md",
        "spec-review-soundness-refine.md",
        "plan-review-exec.md",
        "plan-review-exec-refine.md",
        "plan-review-coverage.md",
        "plan-review-coverage-refine.md",
    ];
    for f in reviewers {
        let t = std::fs::read_to_string(dir.join(f)).unwrap();
        assert!(
            t.to_lowercase().contains("line-by-line"),
            "{f}: missing line-by-line clause"
        );
        assert!(
            t.contains("git blame") && t.contains("log -L"),
            "{f}: missing git archaeology"
        );
    }
    let ri = std::fs::read_to_string(dir.join("review-implement.md")).unwrap();
    assert!(
        ri.contains("prism") && ri.contains("nav_"),
        "review-implement missing prism block"
    );
    let synth = std::fs::read_to_string(dir.join("implement-review-light-synth.md")).unwrap();
    assert!(synth.contains("{{reviewer}}") && !synth.contains("{{reviewer_claude}}"));
    let refine = std::fs::read_to_string(dir.join("review-implement-refine.md")).unwrap();
    assert!(
        !refine.contains("VERDICT"),
        "review-implement-refine must not emit a VERDICT (synth decides)"
    );
}

#[test]
fn resume_lang_arg_maps_all_cases() {
    assert_eq!(super::resume_lang_arg(&None), LangArg::Auto);
    assert_eq!(super::resume_lang_arg(&Some("none".into())), LangArg::None);
    assert_eq!(
        super::resume_lang_arg(&Some("rust".into())),
        LangArg::Explicit("rust".into())
    );
}

fn lsp_spec(env: Vec<(String, String)>) -> bridge_core::mcp::McpServerSpec {
    bridge_core::mcp::McpServerSpec {
        name: "lsp".into(),
        command: "/usr/local/bin/lsp-mcp".into(),
        args: vec![],
        env: env
            .into_iter()
            .map(|(name, value)| (name, value.into()))
            .collect(),
    }
}

fn prism_spec() -> bridge_core::mcp::McpServerSpec {
    bridge_core::mcp::McpServerSpec {
        name: "prism".into(),
        command: "/opt/prism".into(),
        args: vec![],
        env: vec![("RUST_LOG".into(), "warn".into())],
    }
}

#[test]
fn apply_lsp_env_sets_env_and_overrides_same_key() {
    let mut specs = vec![
        lsp_spec(vec![
            ("LSP_MCP_LOG".into(), "/log".into()),
            ("CARGO_HOME".into(), "/old-cargo".into()),
        ]),
        prism_spec(),
    ];
    let profile_env = vec![
        ("CARGO_HOME".into(), "/cargo".into()),
        ("CARGO_NET_OFFLINE".into(), "true".into()),
    ];
    super::apply_lsp_env(&mut specs, &profile_env);
    let lsp = specs.iter().find(|s| s.name == "lsp").unwrap();
    assert!(lsp
        .env
        .iter()
        .any(|(k, v)| k == "LSP_MCP_LOG" && v.resolved_value() == "/log"));
    assert!(
        lsp.env
            .iter()
            .any(|(k, v)| k == "CARGO_HOME" && v.resolved_value() == "/cargo"),
        "profile must override existing CARGO_HOME"
    );
    assert!(
        lsp.env
            .iter()
            .any(|(k, v)| k == "CARGO_NET_OFFLINE" && v.resolved_value() == "true"),
        "profile must add CARGO_NET_OFFLINE"
    );
    // EXACT order: profile env first (CARGO_*), then the config's non-overridden entry (LSP_MCP_LOG),
    // and the overridden CARGO_HOME appears ONCE with the profile value -- byte-for-byte with the
    // pre-move render order (CARGO_* before LSP_MCP_LOG).
    assert_eq!(
        lsp.env,
        vec![
            ("CARGO_HOME".into(), "/cargo".into()),
            ("CARGO_NET_OFFLINE".into(), "true".into()),
            ("LSP_MCP_LOG".into(), "/log".into()),
        ]
    );
    // prism untouched
    let prism = specs.iter().find(|s| s.name == "prism").unwrap();
    assert_eq!(prism.env, vec![("RUST_LOG".into(), "warn".into())]);
}

#[test]
fn apply_lsp_env_no_op_when_no_lsp_spec() {
    let mut specs = vec![prism_spec()];
    super::apply_lsp_env(&mut specs, &[("CARGO_HOME".into(), "/cargo".into())]);
    assert_eq!(specs[0].env, vec![("RUST_LOG".into(), "warn".into())]);
}

#[test]
fn drop_lsp_removes_only_lsp_spec() {
    let mut specs = vec![lsp_spec(vec![]), prism_spec()];
    super::drop_lsp(&mut specs);
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].name, "prism");
}

#[test]
fn apply_warm_lsp_injects_env_mounts_and_target_vol() {
    // NOTE: the hardcoded `rust_profile()` has EMPTY lsp_env (profile.rs:119) — the real lsp_env lives on
    // the CONFIG profile (containerized.toml). So build a profile WITH lsp_env populated via `from_parts`.
    // `McpServerSpec.env` and `LanguageProfile.lsp_env` are BOTH `Vec<(String, String)>` (mcp.rs:18,
    // profile.rs:50). `lsp_env` is private → must use the constructor.
    let p = bridge_core::profile::LanguageProfile::from_parts(
        "rust".into(),
        "cargo fetch --locked".into(),
        "a2a-impl-lsp-cache".into(),
        "/cargo".into(),       // dep_cache_path → the Lsp-ctx mount target
        "/cache/cargo".into(), // verify_cache_path (unused here)
        vec![],                // fetch_env
        vec![
            // lsp_env (the thing under test)
            ("CARGO_HOME".into(), "/cargo".into()),
            ("CARGO_NET_OFFLINE".into(), "true".into()),
        ],
        vec![
            ("CARGO_HOME".into(), "/cargo".into()),
            ("CARGO_NET_OFFLINE".into(), "true".into()),
        ], // writer_env
        vec![], // verify_env
        None,   // image
        vec![], // verify_commands
    );
    let mut mcp = vec![bridge_core::mcp::McpServerSpec {
        name: "lsp".into(),
        command: "/usr/local/bin/lsp-mcp".into(),
        args: vec!["--repo".into(), "{cwd}".into()],
        env: vec![],
    }];
    let mut vols: Vec<String> = vec![];
    super::apply_warm_lsp(
        &mut mcp,
        &mut vols,
        Some(&p),
        Some("warmvol"),
        std::path::Path::new("/tmp/repo"),
    );
    // env injected onto the lsp spec (tuple access — env is Vec<(String,String)>)
    assert!(
        mcp[0].env.iter().any(|(k, _)| k == "CARGO_HOME"),
        "lsp env missing CARGO_HOME: {:?}",
        mcp[0].env
    );
    // warm dep cache mounted (because warm vol is Some) + the per-repo target vol mounted
    assert!(
        vols.iter().any(|v| v.contains("warmvol")),
        "missing /cargo mount: {vols:?}"
    );
    assert!(
        vols.iter().any(|v| v.ends_with(":/lsp-target")),
        "missing /lsp-target mount: {vols:?}"
    );
}

#[test]
fn apply_warm_writer_env_wraps_agent_only_when_cache_exists() {
    let p = bridge_core::profile::LanguageProfile::from_parts(
        "rust".into(),
        "cargo fetch --locked".into(),
        "a2a-impl-lsp-cache".into(),
        "/cargo".into(),
        "/cache".into(),
        vec![],
        vec![("LSP_ONLY".into(), "yes".into())],
        vec![
            ("CARGO_HOME".into(), "/cargo".into()),
            ("CARGO_NET_OFFLINE".into(), "true".into()),
        ],
        vec![],
        None,
        vec![],
    );
    let mut cmd = "codex-acp".to_string();
    let mut args = vec!["-c".to_string(), "approval_policy=never".to_string()];
    super::apply_warm_writer_env(&mut cmd, &mut args, Some(&p), Some("warmvol"));
    assert_eq!(cmd, "env");
    assert_eq!(
        args,
        vec![
            "--",
            "CARGO_HOME=/cargo",
            "CARGO_NET_OFFLINE=true",
            "codex-acp",
            "-c",
            "approval_policy=never",
        ]
    );

    let mut cold_cmd = "codex-acp".to_string();
    let mut cold_args = vec!["--flag".to_string()];
    super::apply_warm_writer_env(&mut cold_cmd, &mut cold_args, Some(&p), None);
    assert_eq!(cold_cmd, "codex-acp");
    assert_eq!(cold_args, vec!["--flag"]);
}

#[test]
fn build_session_rpc_covers_subcommands_and_validation() {
    let args = |s: &[&str]| s.iter().map(|v| v.to_string()).collect::<Vec<_>>();

    let (m, p) = super::build_session_rpc(&args(&["list"])).expect("list");
    assert_eq!(m, "SessionList");
    assert_eq!(p, serde_json::json!({}));

    let (m, p) = super::build_session_rpc(&args(&["status", "ctx-1"])).expect("status");
    assert_eq!(m, "SessionStatus");
    assert_eq!(p, serde_json::json!({ "contextId": "ctx-1" }));

    for (sub, expected_method) in [
        ("handoff-preview", "SessionHandoffPreview"),
        ("release", "SessionRelease"),
        ("cancel", "SessionCancel"),
        ("compact", "SessionCompact"),
    ] {
        let (m, p) = super::build_session_rpc(&args(&[sub, "ctx-1"])).expect(sub);
        assert_eq!(m, expected_method);
        assert_eq!(p, serde_json::json!({ "contextId": "ctx-1" }));
    }

    let (m, p) = super::build_session_rpc(&args(&["clear", "ctx-2"])).expect("clear");
    assert_eq!(m, "SessionClear");
    assert_eq!(
        p,
        serde_json::json!({ "contextId": "ctx-2", "force": false })
    );

    let (m, p) =
        super::build_session_rpc(&args(&["clear", "ctx-2", "--force"])).expect("clear --force");
    assert_eq!(m, "SessionClear");
    assert_eq!(
        p,
        serde_json::json!({ "contextId": "ctx-2", "force": true })
    );

    let err = super::build_session_rpc(&args(&[]))
        .unwrap_err()
        .to_string();
    assert!(err.contains("missing subcommand"), "got: {err}");

    let err = super::build_session_rpc(&args(&["bogus"]))
        .unwrap_err()
        .to_string();
    assert!(err.contains("unknown subcommand"), "got: {err}");

    let err = super::build_session_rpc(&args(&["release"]))
        .unwrap_err()
        .to_string();
    assert!(err.contains("missing <contextId>"), "got: {err}");

    let tmp = tempfile::tempdir().expect("tempdir");
    let input = tmp.path().join("note.txt");
    std::fs::write(&input, "hello").expect("write");
    let (m, p) = super::build_session_rpc(&args(&[
        "inject",
        "ctx-3",
        "--input",
        input.to_str().unwrap(),
        "--append",
        "--dedupe",
        "k1",
    ]))
    .expect("inject");
    assert_eq!(m, "SessionInject");
    assert_eq!(p["contextId"], "ctx-3");
    assert_eq!(p["text"], "hello");
    assert_eq!(p["mode"], "append_next_turn");
    assert_eq!(p["dedupeKey"], "k1");

    let (m, p) = super::build_session_rpc(&args(&[
        "permit",
        "req-1",
        "--context",
        "ctx-4",
        "--generation",
        "7",
        "--op",
        "op-1",
        "--deny",
        "--reason",
        "nope",
    ]))
    .expect("permit deny");
    assert_eq!(m, "SessionPermit");
    assert_eq!(p["requestId"], "req-1");
    assert_eq!(p["contextId"], "ctx-4");
    assert_eq!(p["generation"], 7);
    assert_eq!(p["decision"]["decision"], "deny");
    assert_eq!(p["decision"]["reason"], "nope");

    let err = super::build_session_rpc(&args(&[
        "permit",
        "req-1",
        "--context",
        "ctx-4",
        "--generation",
        "7",
        "--op",
        "op-1",
        "--approve",
        "--deny",
    ]))
    .unwrap_err()
    .to_string();
    assert!(err.contains("choose exactly one"), "got: {err}");
}

#[tokio::test]
async fn session_cmd_refuses_unset_admin_token_env_before_network() {
    let args: Vec<String> = [
        "list",
        "--admin-token-env",
        "A2A_BRIDGE_DEFINITELY_UNSET_TOKEN_FOR_TEST",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let err = super::session_cmd(&args).await.unwrap_err().to_string();
    assert!(err.contains("is not set"), "got: {err}");
}

#[test]
fn select_operator_container_authority_enforces_unique_known_match() {
    use super::{
        select_operator_container_authority, OperatorContainerAuthorityV1,
        OperatorIdentityObservationV1,
    };
    let id = |s: &str| bridge_core::reaper::ContainerRuntimeIdentityV1 {
        immutable_container_id: s.to_string(),
        ownership_labels: Default::default(),
    };

    assert_eq!(
        select_operator_container_authority(vec![
            ("docker".into(), OperatorIdentityObservationV1::Absent),
            (
                "podman".into(),
                OperatorIdentityObservationV1::Found(id("c1"))
            ),
        ]),
        Some(OperatorContainerAuthorityV1 {
            runtime: "podman".into(),
            identity: id("c1"),
        })
    );
    // Ambiguous duplicate match across runtimes must fail closed.
    assert_eq!(
        select_operator_container_authority(vec![
            (
                "docker".into(),
                OperatorIdentityObservationV1::Found(id("c1"))
            ),
            (
                "podman".into(),
                OperatorIdentityObservationV1::Found(id("c2"))
            ),
        ]),
        None
    );
    // Unknown observation on another runtime must fail closed.
    assert_eq!(
        select_operator_container_authority(vec![
            (
                "docker".into(),
                OperatorIdentityObservationV1::Found(id("c1"))
            ),
            ("podman".into(), OperatorIdentityObservationV1::Unknown),
        ]),
        None
    );
}

#[test]
fn containers_cmd_handles_help_and_flag_errors() {
    let args = |s: &[&str]| s.iter().map(|v| v.to_string()).collect::<Vec<_>>();
    super::containers_cmd(&args(&["--help"])).expect("help succeeds");

    let err = super::containers_cmd(&args(&["list", "--bogus"]))
        .unwrap_err()
        .to_string();
    assert!(err.contains("unknown flag"), "got: {err}");

    let err = super::containers_cmd(&args(&["reap", "--config"]))
        .unwrap_err()
        .to_string();
    assert!(err.contains("--config needs a value"), "got: {err}");
}

#[tokio::test]
async fn batch_cmd_validates_subcommand_and_required_ids() {
    let args = |s: &[&str]| s.iter().map(|v| v.to_string()).collect::<Vec<_>>();
    super::batch_cmd(&args(&["--help"])).await.expect("help");

    let err = super::batch_cmd(&args(&[])).await.unwrap_err().to_string();
    assert!(err.contains("missing subcommand"), "got: {err}");

    let err = super::batch_cmd(&args(&["unknown"]))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("unknown subcommand"), "got: {err}");

    let err = super::batch_cmd(&args(&["status"]))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("missing <batch-id>"), "got: {err}");

    let err = super::batch_cmd(&args(&["cancel"]))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("missing <batch-id>"), "got: {err}");
}

#[test]
fn submit_handoff_and_error_helpers_preserve_contract() {
    let args = |s: &[&str]| s.iter().map(|v| v.to_string()).collect::<Vec<_>>();

    super::validate_handoff_args(&args(&["--input", "a.md"])).expect("no handoff ok");
    super::validate_handoff_args(&args(&[
        "--handoff-from",
        "ctx-old",
        "--context",
        "ctx-new",
        "--agent",
        "claude",
    ]))
    .expect("valid handoff ok");

    // Mutually exclusive with --fork-from
    assert!(super::validate_handoff_args(&args(&[
        "--handoff-from",
        "ctx-old",
        "--fork-from",
        "ctx-old",
        "--context",
        "ctx-new",
        "--agent",
        "claude",
    ]))
    .is_err());

    // Missing --agent
    assert!(super::validate_handoff_args(&args(&[
        "--handoff-from",
        "ctx-old",
        "--context",
        "ctx-new",
    ]))
    .is_err());

    let reply = serde_json::json!({ "result": { "task": { "contextId": "ctx-forked" } } });
    assert_eq!(
        super::forked_context_id(&args(&["--fork-from", "ctx-src"]), &reply),
        Some("ctx-forked")
    );
    assert_eq!(super::forked_context_id(&args(&[]), &reply), None);

    assert_eq!(
        super::submit_failure_message(&serde_json::json!({
            "message": "top",
            "data": { "code": "c", "deepest_cause": "root" }
        })),
        "root"
    );
    assert_eq!(
        super::submit_failure_message(&serde_json::json!({
            "message": "top",
            "data": { "code": "c" }
        })),
        "c"
    );
    assert_eq!(
        super::submit_failure_message(&serde_json::json!({ "message": "top" })),
        "top"
    );
}
