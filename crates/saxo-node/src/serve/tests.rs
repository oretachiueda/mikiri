use super::*;
use proptest::prelude::*;
use std::{collections::HashSet, fs, os::unix::fs::PermissionsExt};
use time::macros::{date, datetime, offset, time};

const FIRST: Date = date!(2098 - 06 - 02);
const LAST: Date = date!(2098 - 06 - 04);
const OPEN: OffsetDateTime = datetime!(2098-06-02 02:00 UTC);

impl Schedule {
    fn next(&mut self, now: OffsetDateTime) -> Action {
        self.advance(now, |_| Ok(())).expect("schedule")
    }
}

fn schedule() -> Schedule {
    Schedule {
        dates: [FIRST, LAST].into(),
        offset: offset!(+1),
        expires: LAST,
        start: time!(03:00),
        entry: time!(03:15),
    }
}

#[test]
fn wall_clock_schedule_handles_midnight_late_wake_and_expiry() {
    let mut days = schedule();
    assert_eq!(
        days.action(OPEN - Duration::from_secs(1)),
        Action::Wait(FIRST)
    );
    assert_eq!(days.action(OPEN), Action::Start(FIRST));
    assert_eq!(
        days.action(OPEN + Duration::from_secs(899)),
        Action::Start(FIRST)
    );
    assert_eq!(
        days.action(OPEN + Duration::from_secs(900)),
        Action::Missed(FIRST)
    );
    assert_eq!(
        days.next(datetime!(2098-06-03 03:00 +1)),
        Action::Wait(LAST)
    );
    assert_eq!(
        days.next(datetime!(2098-06-04 03:00 +1)),
        Action::Start(LAST)
    );
    days.dates.pop_front();
    assert_eq!(days.next(datetime!(2098-06-04 03:01 +1)), Action::Done);
    let mut days = schedule();
    days.expires = FIRST;
    assert_eq!(days.next(datetime!(2098-06-04 03:01 +1)), Action::Done);
    assert_eq!(
        schedule().next(datetime!(2098-07-01 03:01 +1)),
        Action::Done
    );
}

proptest! {
    #[test]
    fn arbitrary_clock_jumps_never_repeat_or_start_late(
        observations in prop::collection::vec((-1i64..5, -1800i64..3000), 1..80)
    ) {
        let mut days = schedule();
        let mut launched = HashSet::new();
        for (day, seconds) in observations {
            let now = OPEN + time::Duration::seconds(day * 86400 + seconds);
            if let Action::Start(date) = days.next(now) {
                let local = now.to_offset(days.offset);
                prop_assert_eq!(date, local.date());
                prop_assert!([FIRST, LAST].contains(&date));
                prop_assert!(local.time() >= days.start && local.time() < days.entry);
                prop_assert!(launched.insert(date));
                days.dates.pop_front();
            }
        }
    }
}

fn fixture(root: &Path, body: &str) -> (Supervisor, Args) {
    let script = root.join("child");
    let plan = root.join("plan");
    let journal = root.join("journal");
    fs::write(
        &plan,
        crate::forward_execution_tests::plan_text(datetime!(2098-06-02 12:00 +1), true, 8),
    )
    .expect("plan");
    fs::set_permissions(&plan, fs::Permissions::from_mode(0o600)).expect("plan mode");
    fs::write(
        &script,
        format!(
            r#"#!/bin/sh
set -eu
test "$1" = forward
test "$2" = --token-stdin
test "$3" = --env
test "$4" = sim
cd "$(dirname "$0")"
read -r frame
case "$frame" in *synthetic-access*) ;; *) exit 85 ;; esac
echo started >> calls
{body}
"#
        ),
    )
    .expect("script");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).expect("mode");
    let args = Args {
        command: crate::Command::Forward,
        out: root.join("out"),
        app: root.join("app"),
        account: root.join("account"),
        kill: root.join("kill"),
        redirect: "http://localhost:34567/cb".into(),
        timeout: 30,
        plan: Some(plan.clone()),
        journal: Some(journal),
        halt: Some(root.join("halt")),
        until: Some(time!(05:00)),
        dry_run: true,
    };
    let supervisor = Supervisor {
        _lock: forward_strategy::lock(&args, ".serve.lock").expect("lock"),
        executable: Pinned::read(&script).expect("pin"),
        plan: Pinned::read(&plan).expect("pin"),
        checked: Plan::read(&plan, OffsetDateTime::now_utc()).expect("checked"),
        schedule: schedule(),
    };
    (supervisor, args)
}

fn channel() -> (watch::Sender<AccessGrant>, watch::Receiver<AccessGrant>) {
    watch::channel(Login::for_tests("synthetic-access").grant())
}

#[tokio::test]
async fn fresh_child_each_day_only_after_success() {
    for (body, code, count) in [("exit 0", 0, 2), ("exit 7", 7, 1), ("kill -TERM $$", 1, 1)] {
        let root = tempfile::tempdir().expect("temp");
        let (mut parent, args) = fixture(root.path(), body);
        let calls = root.path().join("calls");
        let clock = || {
            if calls.exists() {
                OPEN + time::Duration::days(2)
            } else {
                OPEN
            }
        };
        let (_tx, mut rx) = channel();
        let mut signals = Signals::new().expect("signals");
        let result = parent.days(&args, &mut rx, &mut signals, clock).await;
        assert_eq!(result.err().map_or(0, |e| e.0), code);
        assert_eq!(
            fs::read_to_string(calls).expect("calls").lines().count(),
            count
        );
    }
}

#[tokio::test]
async fn locks_kill_and_changed_inputs_prevent_spawn() {
    for (file, code) in [("kill", 4), ("plan", 2), ("child", 2)] {
        let root = tempfile::tempdir().expect("temp");
        let (mut parent, args) = fixture(root.path(), "exit 0");
        assert!(forward_strategy::lock(&args, ".serve.lock").is_err());
        assert!(forward_strategy::lock_journal(&args).is_ok());
        fs::write(root.path().join(file), "changed").expect("change");
        let (_tx, mut rx) = channel();
        let mut signals = Signals::new().expect("signals");
        let result = parent.days(&args, &mut rx, &mut signals, || OPEN).await;
        assert_eq!(result.expect_err("refused").0, code);
        assert!(!root.path().join("calls").exists());
    }
}

async fn wait_for_child(root: &Path) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !root.join("calls").exists() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("child did not read the first grant");
}

#[tokio::test]
async fn login_loss_waits_for_child_and_preserves_its_error() {
    for code in [0, 9] {
        let root = tempfile::tempdir().expect("temp");
        let (mut parent, args) = fixture(
            root.path(),
            &format!("cat >/dev/null\necho done > finished\nexit {code}"),
        );
        let (tx, mut rx) = channel();
        let mut signals = Signals::new().expect("signals");
        let lose = async {
            wait_for_child(root.path()).await;
            drop(tx);
        };
        let (result, ()) = tokio::join!(parent.days(&args, &mut rx, &mut signals, || OPEN), lose);
        assert_eq!(
            result.expect_err("lost").0,
            if code == 0 { 3 } else { code }
        );
        assert!(root.path().join("finished").exists());
    }
}

#[tokio::test]
async fn credentials_only_on_stdin_and_updates_reach_child() {
    let root = tempfile::tempdir().expect("temp");
    let (parent, args) = fixture(
        root.path(),
        r#"
read -r next
case "$next" in *updated-access*) ;; *) exit 86 ;; esac
printf "%s\n" "$@"
echo child-stderr >&2
"#,
    );
    let mut command = parent.forward(&args).expect("command");
    assert!(command.as_std().get_envs().next().is_none());
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn");
    let input = child.stdin.take().expect("pipe");
    let (tx, mut rx) = channel();
    let send = send_grants(input, &mut rx);
    let read = async {
        wait_for_child(root.path()).await;
        tx.send(Login::for_tests("updated-access").grant())
            .expect("update");
        drop(tx);
        child.wait_with_output().await.expect("output")
    };
    let (_, output) = tokio::join!(send, read);
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).expect("stdout");
    assert!(
        stdout.contains("--dry-run")
            && stdout.contains("--halt-file")
            && stdout.contains("05:00:00")
    );
    assert!(!stdout.contains("--start"));
    assert!(
        !stdout.contains("synthetic-access")
            && !stdout.contains("updated-access")
            && !stdout.contains("refresh")
    );
    assert_eq!(output.stderr, b"child-stderr\n");
}

#[test]
fn parent_signal_is_forwarded_and_child_reaped() {
    // Isolate the real Unix signal from other tests sharing the harness.
    let Ok(sig) = std::env::var("SAXO_TEST_PARENT_SIGNAL") else {
        for sig in ["TERM", "INT"] {
            let output = std::process::Command::new(std::env::current_exe().expect("harness"))
                .args([
                    "--exact",
                    "serve::tests::parent_signal_is_forwarded_and_child_reaped",
                ])
                .env("SAXO_TEST_PARENT_SIGNAL", sig)
                .output()
                .expect("isolated test");
            assert!(output.status.success(), "{output:?}");
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        }
        return;
    };
    assert!(matches!(sig.as_str(), "TERM" | "INT"));
    let root = tempfile::tempdir().expect("temp");
    let (mut parent, args) = fixture(
        root.path(),
        &format!(
            r#"
trap 'echo done > finished; exit 0' {sig}
kill -{sig} "$PPID"
sleep 1
exit 8
"#
        ),
    );
    crate::get_runtime().block_on(async {
        let (_tx, mut rx) = channel();
        let mut signals = Signals::new().expect("signals");
        let result = parent.days(&args, &mut rx, &mut signals, || OPEN).await;
        assert_eq!(result.expect_err("interrupted").0, 1);
        assert!(root.path().join("finished").exists());
    });
}

#[tokio::test]
async fn loss_while_waiting_and_sleep_during_hash_never_spawn() {
    let root = tempfile::tempdir().expect("temp");
    let (mut parent, args) = fixture(root.path(), "exit 0");
    let mut signals = Signals::new().expect("signals");
    let (tx, mut rx) = channel();
    drop(tx);
    let result = parent.days(&args, &mut rx, &mut signals, || OPEN).await;
    assert_eq!(result.expect_err("lost").0, 3);
    let (_tx, mut rx) = channel();
    let first = std::cell::Cell::new(true);
    let now = || {
        if first.replace(false) {
            OPEN
        } else {
            OPEN + time::Duration::days(3)
        }
    };
    parent
        .days(&args, &mut rx, &mut signals, now)
        .await
        .expect("missed");
    assert!(!root.path().join("calls").exists());
}

fn unresolved(args: &Args) {
    let now = OPEN;
    let plan = Plan::read(args.plan.as_ref().expect("path"), now).expect("plan");
    let journal = forward::journal::Journal::new(
        args.journal.as_ref().expect("path"),
        forward::journal::Environment::Sim,
        &plan,
        HashSet::new(),
    );
    let row = saxo_node::forward_state::entry_intent(&plan, &plan.legs[0], now).expect("intent");
    let _permit = journal.begin(row).expect("record");
}

fn assert_human(error: (i32, String)) {
    assert_eq!(error.0, 6);
    assert!(
        error
            .1
            .contains("human must check open orders and position")
    );
}

#[test]
fn unresolved_intent_blocks_prepare_before_login() {
    let root = tempfile::tempdir().expect("temp");
    let (parent, mut args) = fixture(root.path(), "exit 0");
    drop(parent);
    args.until = Some(time!(14:00));
    unresolved(&args);
    assert_human(
        Supervisor::prepare(&args, time!(03:00))
            .err()
            .expect("unsafe startup"),
    );
}

#[tokio::test]
async fn daily_loss_skip_is_a_resolved_day() {
    use forward::journal::{Environment, Journal, Status};

    let root = tempfile::tempdir().expect("temp");
    let (mut parent, args) = fixture(root.path(), "exit 0");
    let plan = &parent.checked;
    let journal = Journal::new(
        root.path().join("journal"),
        Environment::Sim,
        plan,
        HashSet::new(),
    );
    let mut row =
        saxo_node::forward_state::entry_intent(plan, &plan.legs[0], OPEN).expect("intent");
    let _permit = journal.begin(row.clone()).expect("reserve");
    row.status = Status::Skipped;
    row.reason = Some("daily_loss".into());
    row.side = None;
    row.declared_at = None;
    journal.append(&row).expect("skip");
    parent.schedule.dates.truncate(1);
    let (_tx, mut rx) = channel();
    let mut signals = Signals::new().expect("signals");
    parent
        .days(&args, &mut rx, &mut signals, || OPEN)
        .await
        .expect("flat day");
    assert!(root.path().join("calls").exists());
}

#[tokio::test]
async fn unresolved_after_success_or_missed_day_requires_human() {
    for missed in [false, true] {
        let root = tempfile::tempdir().expect("temp");
        let (mut parent, args) = fixture(root.path(), "exit 0");
        parent.schedule.dates.truncate(1);
        unresolved(&args);
        let original = fs::read(root.path().join("journal")).expect("journal");
        let (_tx, mut rx) = channel();
        let mut signals = Signals::new().expect("signals");
        let clock = || {
            if missed {
                OPEN + time::Duration::hours(1)
            } else {
                OPEN
            }
        };
        let result = parent.days(&args, &mut rx, &mut signals, clock).await;
        assert_human(result.expect_err("unsafe to continue"));
        assert_eq!(root.path().join("calls").exists(), !missed);
        assert_eq!(
            fs::read(root.path().join("journal")).expect("journal"),
            original
        );
    }
}

#[test]
fn closed_stderr_does_not_abort_supervisor_or_forward() {
    for case in [
        "serve::tests::loss_while_waiting_and_sleep_during_hash_never_spawn",
        "forward_execution_tests::forward_frozen_server_quote_misses_entry_without_orders",
    ] {
        let (reader, writer) = std::io::pipe().expect("pipe");
        drop(reader);
        let output = std::process::Command::new(std::env::current_exe().expect("harness"))
            .args(["--exact", case, "--nocapture"])
            .stderr(writer)
            .output()
            .expect("test");
        assert!(output.status.success(), "{case}: {output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    }
}

#[test]
fn hangup_stops_waiting_or_feeds_running_child_to_completion() {
    let Ok(mode) = std::env::var("SAXO_TEST_HANGUP") else {
        for mode in ["waiting", "running"] {
            let output = std::process::Command::new(std::env::current_exe().expect("harness"))
                .args([
                    "--exact",
                    "serve::tests::hangup_stops_waiting_or_feeds_running_child_to_completion",
                ])
                .env("SAXO_TEST_HANGUP", mode)
                .output()
                .expect("isolated test");
            assert!(output.status.success(), "{mode} {output:?}");
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        }
        return;
    };
    let root = tempfile::tempdir().expect("temp");
    let (mut parent, args) = fixture(
        root.path(),
        r#"
trap 'exit 87' HUP
kill -HUP "$PPID"
echo ready > hup
read -r next
case "$next" in *updated-access*) ;; *) exit 88 ;; esac
echo done > finished
"#,
    );
    crate::get_runtime().block_on(async {
        let (tx, mut rx) = channel();
        let mut signals = Signals::new().expect("signals");
        let waiting = mode == "waiting";
        let now = || {
            if waiting {
                OPEN - Duration::from_secs(60)
            } else {
                OPEN
            }
        };
        let notify = async {
            if waiting {
                let status = std::process::Command::new("/bin/kill")
                    .args(["-HUP", &std::process::id().to_string()])
                    .status()
                    .expect("signal");
                assert!(status.success());
            } else {
                while !root.path().join("hup").exists() {
                    sleep(Duration::from_millis(10)).await;
                }
                sleep(Duration::from_millis(100)).await;
                tx.send(Login::for_tests("updated-access").grant())
                    .expect("new token");
            }
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(parent.days(&args, &mut rx, &mut signals, now), notify)
        })
        .await
        .expect("hangup timeout");
        assert_eq!(result.expect_err("interrupted").0, 1);
        assert_eq!(root.path().join("finished").exists(), !waiting);
    });
}

#[test]
fn independent_schedule_table() {
    let first = date!(2098 - 06 - 06);
    let last = date!(2098 - 06 - 11);
    for (utc, launched, expected) in [
        (
            datetime!(2098-06-06 01:59:59 UTC),
            false,
            Action::Wait(first),
        ),
        (
            datetime!(2098-06-06 02:00:00 UTC),
            false,
            Action::Start(first),
        ),
        (
            datetime!(2098-06-06 02:10:59 UTC),
            false,
            Action::Start(first),
        ),
        (
            datetime!(2098-06-06 02:11:00 UTC),
            false,
            Action::Wait(last),
        ),
        (
            datetime!(2098-06-05 23:00:00 UTC),
            false,
            Action::Wait(first),
        ),
        (
            datetime!(2098-06-06 23:00:00 UTC),
            false,
            Action::Wait(last),
        ),
        (
            datetime!(2098-06-11 02:05:00 UTC),
            false,
            Action::Start(last),
        ),
        (datetime!(2098-06-11 03:10:00 UTC), false, Action::Done),
        (datetime!(2098-06-16 02:05:00 UTC), false, Action::Done),
        (datetime!(2098-06-06 02:05:00 UTC), true, Action::Wait(last)),
    ] {
        let mut days = Schedule {
            dates: [first, last, date!(2098 - 06 - 16)].into(),
            offset: offset!(+1),
            expires: last,
            start: time!(03:00),
            entry: time!(03:11),
        };
        if launched {
            assert_eq!(
                days.next(datetime!(2098-06-06 02:00 UTC)),
                Action::Start(first)
            );
            days.dates.pop_front();
        }
        assert_eq!(days.next(utc), expected, "{utc}");
    }
}

#[tokio::test]
async fn wake_helper_tracks_parent_in_separate_process_group() {
    let dir = tempfile::tempdir().expect("temp");
    let program = dir.path().join("caffeinate");
    assert!(prevent_sleep(&program).is_none());
    fs::write(
        &program,
        r#"#!/bin/sh
set -eu
test "$*" = "-i -s -w $PPID"
test "$(/bin/ps -o pgid= -p $$ | tr -d ' ')" = "$$"
"#,
    )
    .expect("helper");
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).expect("mode");
    let mut child = prevent_sleep(&program).expect("spawn helper");
    assert!(child.wait().await.expect("wait").success());
}
