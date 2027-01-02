use super::*;
use crate::Command;
use proptest::prelude::*;
use saxo_node::forward_state::{ForwardState, entry_intent};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use time::macros::datetime;

const ENTRY: &str = "A-20980101-ENTRY-SIM";
const EXIT: &str = "A-20980101-EXIT-SIM-2";
const STOP: &str = "A-20980101-EXIT-SIM-1";
const NOW: OffsetDateTime = datetime!(2098-01-02 11:00 UTC);
const START: OffsetDateTime = datetime!(2098-01-01 12:00 UTC);

struct Case {
    dir: tempfile::TempDir,
    plan: Plan,
    args: Args,
}
impl Case {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("dir");
        let root = dir.path();
        let path = root.join("plan");
        let text = crate::forward_execution_tests::plan_text(START, false, 10)
            .replace("expires = \"2098-01-01\"", "expires = \"2098-01-03\"")
            .replace("[\"2098-01-01\"]", "[\"2098-01-01\", \"2098-01-02\"]")
            .replace(
                "enabled = false, width_ppm = 0",
                "enabled = true, width_ppm = 10000",
            )
            .replace("stop = 0, exit", "stop = 1, exit");
        fs::write(&path, text).expect("write");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("mode");
        let plan = Plan::read(&path, NOW).expect("plan");
        let args = Args {
            command: Command::Recover,
            out: root.into(),
            app: root.join("absent"),
            account: root.join("absent"),
            kill: root.join("kill"),
            redirect: String::new(),
            timeout: 30,
            plan: Some(path),
            journal: Some(root.join("journal")),
            halt: Some(root.join("halt")),
            until: None,
            dry_run: false,
        };
        Self { dir, plan, args }
    }
    fn journal(&self) -> Journal<'_> {
        Journal::new(
            self.args.journal.as_ref().expect("path"),
            Environment::Sim,
            &self.plan,
            Default::default(),
        )
    }
    fn bytes(&self) -> Vec<u8> {
        fs::read(self.args.journal.as_ref().expect("path")).expect("journal")
    }
    fn add(&self, row: Row) {
        self.journal().append(&row).expect("append");
    }
    fn row(&self, leg: usize, action: Action) -> Row {
        let mut r = entry_intent(&self.plan, &self.plan.legs[leg], START).expect("intent");
        r.action = action;
        match action {
            Action::Entry => {
                r.fill_price = Some(Milli(100_000));
                r.fill_time = Some(r.recorded_at.clone());
                r.status = Status::Filled;
                r.order_id = Some((10 + leg).to_string());
                r.source_sha256 = Some("a".repeat(64));
                r.units = Some(1000);
            }
            Action::Declare => r.units = Some(1000),
            Action::Kill | Action::Halt => {
                r.status = if action == Action::Kill {
                    Status::Killed
                } else {
                    Status::Halted
                };
                r.side = None;
                r.declared_at = None;
            }
            _ => panic!("unsupported fixture"),
        }
        r
    }
    fn exit(&self, key: &str, cancel: bool) {
        let mut row = self.row(0, Action::Declare);
        row.side = Some(Side::Sell);
        row.idem_key = key.to_owned();
        self.add(row.clone());
        if cancel {
            row.action = Action::Cancel;
            row.side = None;
            row.units = None;
            self.add(row);
        }
    }
    fn work(&self) -> Work<'_> {
        Work::load(&self.args, &self.plan)
            .expect("load")
            .expect("work")
    }
    fn apply(&self, data: Vec<Value>) -> anyhow::Result<()> {
        let before = self.bytes();
        let result = (|| {
            let work = Work::load(&self.args, &self.plan)?.context("unexpected no-op")?;
            let evidence = broker::synthetic(&work, data, NOW)?;
            work.apply(&evidence, |_| Ok(()))
        })();
        if result.is_err() {
            assert_eq!(before, self.bytes());
        }
        result
    }
    fn check(&self, pnl: i64) -> Vec<Row> {
        let j = self.journal();
        let state = j.replay(&Default::default()).expect("flat");
        let rows = j.read().expect("rows");
        assert!(resolved(&state, &rows));
        assert_eq!(state.realized_milli, pnl);
        let hash = rows
            .last()
            .expect("last")
            .source_sha256
            .as_ref()
            .expect("digest");
        let path = self.dir.path().join(format!("recover-{hash}.json"));
        assert_eq!(path.metadata().expect("file").mode() & 0o7777, 0o600);
        let bytes = fs::read(path).expect("evidence");
        let expected: String = Sha256::digest(&bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(hash, &expected);
        for secret in [
            "synthetic-account",
            "synthetic-id",
            "synthetic-access",
            "foreign-secret",
        ] {
            assert!(!String::from_utf8_lossy(&bytes).contains(secret));
            assert!(!String::from_utf8_lossy(&self.bytes()).contains(secret));
        }
        let before = self.bytes();
        assert!(
            Work::load(&self.args, &self.plan)
                .expect("second run")
                .is_none()
        );
        assert_eq!(before, self.bytes());
        rows
    }
}
fn activity(id: u32, key: &str, status: &str, units: i64) -> Value {
    let mut row = json!({"OrderId":id.to_string(), "LogId":(id+100).to_string(),
        "Uic":42, "AssetType":"FxSpot", "Status":status, "SubStatus":"Confirmed",
        "Amount":units, "BuySell":if key==ENTRY {"Buy"} else {"Sell"},
        "ActivityTime":"2098-01-01T12:10:00Z", "AccountId":"synthetic-id", "AccountKey":"synthetic-account",
        "Comment":"foreign-secret","Other":{"AccessToken":"synthetic-access"}});
    if !key.is_empty() {
        row["ExternalReference"] = json!(key);
    }
    if matches!(status, "PartialFill" | "FinalFill") {
        row["FillAmount"] = json!(units);
        row["FilledAmount"] = json!(units);
        row["ExecutionPrice"] = json!(101.234);
    }
    row
}

#[derive(Default)]
struct Server {
    history: Vec<Value>,
    orders: Vec<Value>,
    positions: Vec<Value>,
}
async fn run_server(case: &Case, mut server: Server) -> anyhow::Result<Vec<String>> {
    let before = case.bytes();
    let trace = Arc::new(Mutex::new(Vec::new()));
    let record = trace.clone();
    let (base, task) = saxo::test_support::serve(move |method, path, _| {
        record.lock().expect("trace").push(format!("{method} {path}"));
        let empty = json!({"Data":[], "__count":0});
        match path.split('?').next().expect("path") {
            "/port/v1/accounts/me" => json!({"Data":[{"AccountKey":"synthetic-account", "AccountId":"synthetic-id","Active":true,"IsTrialAccount":true,"LegalAssetTypes":["FxSpot"]}]}),
            "/port/v1/orders/me" => server.orders.pop().unwrap_or(empty),
            "/port/v1/positions/me" => server.positions.pop().unwrap_or(empty),
            "/cs/v1/audit/orderactivities" => server.history.pop().unwrap_or(empty),
            _ => panic!("unexpected route"),
        }
    }).await;
    let port = base
        .rsplit_once(':')
        .expect("base")
        .1
        .parse()
        .expect("port");
    let reader = SimReader::loopback(port).expect("loopback");
    let work = case.work();
    let start = tokio::time::Instant::now();
    let result = broker::collect(reader, "synthetic-account", &work.rows, work.from, || NOW)
        .await
        .and_then(|evidence| work.apply(&evidence, |_| Ok(())));
    let trace = trace.lock().expect("requests").clone();
    assert!(!task.is_finished());
    task.abort();
    assert!(trace.iter().all(|request| request.starts_with("GET ")));
    if result.is_err() {
        assert_eq!(before, case.bytes());
    } else {
        assert!(start.elapsed().as_secs() >= 3);
        assert!(
            trace[3].contains(
                "FromDateTime=2098-01-01T00%3A00%3A00Z&ToDateTime=2098-01-02T11%3A00%3A00Z"
            )
        );
        assert!(trace[trace.len() - 2].contains("orders/me"));
        assert!(trace[trace.len() - 1].contains("positions/me"));
    }
    result.map(|()| trace)
}

#[tokio::test]
async fn kill_only_resumes_each_leg_last_on_the_kill_date_and_keeps_file() {
    let c = Case::new();
    fs::write(&c.args.kill, "blocked").expect("kill");
    c.add(c.row(0, Action::Kill));
    c.add(c.row(1, Action::Kill));
    let trace = run_server(&c, Server::default()).await.expect("recover");
    assert_eq!(trace.len(), 6);
    let rows = c.check(0);
    assert_eq!(rows.len(), 4);
    for (resume, kill) in rows[2..].iter().zip(&rows[..2]) {
        assert_eq!(resume.action, Action::Resume);
        assert_eq!(resume.event_id, kill.event_id);
    }
    assert!(c.args.kill.exists());
}

#[tokio::test]
async fn manual_close_pages_redact_evidence_and_preserve_exact_pnl() {
    let c = Case::new();
    c.add(c.row(0, Action::Entry));
    c.add(c.row(0, Action::Kill));
    let mut second = activity(21, "foreign-secret", "FinalFill", 700);
    second["ExecutionPrice"] = json!(101.235);
    let server = Server {
        history: vec![
            json!({"Data":[recorded_entry(),second],"__count":3,"__nextPoll":"future"}),
            json!({"Data":[activity(20,"","FinalFill",300)],"__count":3,"__next":"/cs/v1/audit/orderactivities?$skip=1"}),
        ],
        ..Default::default()
    };
    let trace = run_server(&c, server).await.expect("recover");
    assert!(trace[4].ends_with("&%24skip=1"));
    let rows = c.check(1_234_700);
    assert_eq!(rows[2].action, Action::ManualClose);
    assert_eq!(rows[2].reason.as_deref(), Some("kill_manual_close"));
    assert_eq!(rows[3].action, Action::Resume);
}

#[tokio::test]
async fn stop_fill_completes_pending_cancel_and_following_forward_day_starts() {
    let c = Case::new();
    c.add(c.row(0, Action::Entry));
    c.exit(STOP, true);
    let mut cancel = activity(20, STOP, "Cancelled", 1000);
    cancel["SubStatus"] = json!("Requested");
    let server = Server {
        history: vec![
            json!({"__count":3,"Data":[recorded_entry(),cancel,activity(20,STOP,"FinalFill",1000)]}),
        ],
        ..Default::default()
    };
    run_server(&c, server).await.expect("recover");
    let rows = c.check(1_234_000);
    assert_eq!(rows.last().expect("stop").action, Action::StopExit);
    forward_strategy::ensure_flat(&c.args, &c.plan).expect("serve preflight");
    let journal = c.journal();
    let replay = journal.replay(&Default::default()).expect("replay");
    assert_eq!(replay.cancellations[0].state, OrderState::Done);
    let state =
        ForwardState::prepare(&c.plan, &journal, &replay, 0, NOW, &c.args.kill).expect("forward");
    assert!(state.permits.contains_key("A-20980102-ENTRY-SIM"));
    let now = datetime!(2098-01-02 12:00:05 UTC);
    let quote = forward::decide::Quote {
        bid_milli: 100000,
        ask_milli: 100001,
        ts_event: now,
        ts_init: now,
    };
    let next = forward::decide::next(&c.plan, &replay.input(now, "A", Some(quote), None, &c.plan));
    assert!(
        matches!(next, forward::decide::Action::Open { .. }),
        "{next:?}"
    );
}

#[test]
fn unresolved_exit_and_partial_then_canceled_use_forward_accounting() {
    for n in [400, 1000] {
        let c = Case::new();
        c.add(c.row(0, Action::Entry));
        c.exit(EXIT, false);
        let mut data = vec![activity(20, EXIT, "FinalFill", n)];
        if n < 1000 {
            data[0]["Status"] = json!("PartialFill");
            data[0]["Amount"] = json!(1000);
            let mut canceled = activity(20, EXIT, "Cancelled", 1000);
            canceled["LogId"] = json!("121");
            canceled["FilledAmount"] = json!(n);
            data.push(canceled);
            data.push(activity(22, "", "FinalFill", 1000 - n));
        }
        data.push(recorded_entry());
        c.apply(data).expect("recover exit");
        let rows = c.check(1_234_000);
        assert_eq!(rows[2].action, Action::Exit);
        assert_eq!(rows[2].units, Some(n));
        if n < 1000 {
            assert_eq!(rows[2].status, Status::Partial);
        }
    }
}

#[test]
fn missing_and_zero_fill_declarations_use_terminal_outcomes() {
    for (status, reason) in [
        ("Cancelled", "canceled"),
        ("Expired", "expired"),
        ("Rejected", "rejected"),
        ("", "not_found_at_broker"),
    ] {
        let c = Case::new();
        c.add(c.row(0, Action::Declare));
        let mut cancel = c.row(0, Action::Declare);
        cancel.action = Action::Cancel;
        cancel.side = None;
        cancel.units = None;
        c.add(cancel);
        c.apply(if status.is_empty() {
            vec![]
        } else {
            vec![activity(20, ENTRY, status, 1000)]
        })
        .expect("recover");
        let rows = c.check(0);
        assert_eq!(rows[2].reason.as_deref(), Some(reason));
        assert_eq!(
            rows[2].status,
            if status.is_empty() {
                Status::Missed
            } else {
                Status::Skipped
            }
        );
    }
    let c = Case::new();
    c.add(c.row(0, Action::Entry));
    c.exit(EXIT, false);
    c.apply(vec![recorded_entry(), activity(22, "", "FinalFill", 1000)])
        .expect("missing exit");
    assert_eq!(
        c.check(1_234_000)[2].reason.as_deref(),
        Some("not_sent_not_found_at_broker")
    );
}

#[test]
fn dispatch_age_confirmation_and_coverage_are_mandatory() {
    let c = Case::new();
    let mut marker = c.row(0, Action::Declare);
    c.add(marker.clone());
    marker.correction_of = Some(ENTRY.into());
    marker.reason = Some("entry_dispatch".into());
    marker.recorded_at = "2098-01-02T10:50:01Z".into();
    c.add(marker);
    let unrelated = activity(20, "", "Expired", 1000);
    assert!(c.apply(vec![unrelated.clone()]).is_err());
    let work = c.work();
    let before = c.bytes();
    let mut evidence = broker::synthetic(&work, vec![unrelated], NOW + time::Duration::seconds(1))
        .expect("evidence");
    assert!(work.apply(&evidence, |_| bail!("declined")).is_err());
    assert_eq!(before, c.bytes());
    evidence.from = NOW;
    assert!(work.apply(&evidence, |_| Ok(())).is_err());
    assert_eq!(before, c.bytes());
}

#[test]
fn refuses_partial_wrong_side_early_extra_and_ambiguous_manual_fills() {
    let c = Case::new();
    c.add(c.row(0, Action::Entry));
    c.add(c.row(0, Action::Kill));
    let close = activity(20, "", "FinalFill", 1000);
    let mut wrong = close.clone();
    wrong["BuySell"] = json!("Buy");
    let mut early = close.clone();
    early["ActivityTime"] = json!("2098-01-01T11:59:59Z");
    for mut data in [
        vec![activity(20, "", "FinalFill", 999)],
        vec![close.clone(), activity(21, "", "FinalFill", 1)],
        vec![wrong],
        vec![early],
        vec![activity(20, STOP, "FinalFill", 1000)],
    ] {
        data.push(recorded_entry());
        assert!(c.apply(data).is_err());
    }
    c.add(c.row(1, Action::Entry));
    assert!(c.apply(vec![close]).is_err());
}

#[test]
fn halt_file_loss_threshold_and_halted_replay_cannot_be_cleared() {
    let c = Case::new();
    c.add(c.row(0, Action::Kill));
    c.add(c.row(0, Action::Halt));
    assert!(c.apply(vec![]).is_err());
    let c = Case::new();
    c.add(c.row(0, Action::Kill));
    fs::write(c.args.halt.as_ref().expect("halt"), "").expect("halt");
    assert!(c.apply(vec![]).is_err());
    let mut c = Case::new();
    c.plan.halt_threshold_milli = c.plan.base_capital_milli - 1000;
    c.add(c.row(0, Action::Entry));
    c.add(c.row(0, Action::Kill));
    let mut loss = activity(20, "", "FinalFill", 1000);
    loss["ExecutionPrice"] = json!(99.999);
    assert!(c.apply(vec![recorded_entry(), loss]).is_err());
}

#[tokio::test]
async fn broker_must_be_flat_twice_and_history_must_be_complete() {
    let case = Case::new();
    case.add(case.row(0, Action::Kill));
    let mut unconfirmed = activity(21, "", "FinalFill", 1000);
    unconfirmed["SubStatus"] = json!("Requested");
    let open = json!({"Data":[{"AssetType":"FxSpot","Uic":42,"Status":"Working"}]});
    for server in [
        Server {
            orders: vec![open.clone()],
            ..Default::default()
        },
        Server {
            positions: vec![
                json!({"Data":[{"PositionBase":{"AssetType":"FxSpot","Uic":42,"Amount":-5,"IsForceOpen":false}}]}),
            ],
            ..Default::default()
        },
        Server {
            orders: vec![open, json!({"Data":[]})],
            ..Default::default()
        },
        Server {
            history: vec![
                json!({"__count":2,"Data":[activity(20,"","Cancelled",1)],"__next":"https://wrong.invalid/?$skip=1"}),
            ],
            ..Default::default()
        },
        Server {
            history: vec![json!({"__count":1,"Data":[]})],
            ..Default::default()
        },
        Server {
            history: vec![json!({"__count":1,"Data":[unconfirmed]})],
            ..Default::default()
        },
        Server {
            history: vec![json!({"__count":1,"Data":[activity(20,"","Placed",1)]})],
            ..Default::default()
        },
        Server {
            history: vec![json!({"__count":1,"Data":[activity(20,"","Unknown",1)]})],
            ..Default::default()
        },
        Server {
            history: vec![json!({"__count":1,"Data":[{}]})],
            ..Default::default()
        },
    ] {
        assert!(run_server(&case, server).await.is_err());
    }
}

#[test]
fn crash_between_rows_never_publishes_a_prefix_and_retry_succeeds() {
    if let Some(path) = std::env::var_os("MIKIRI_TEST_CRASH_AFTER_STAGED_ROW") {
        let mut c = Case::new();
        c.args.journal = Some(path.into());
        c.apply(Vec::new()).expect("must exit inside staging");
        panic!("did not crash");
    }
    let c = Case::new();
    c.add(c.row(0, Action::Declare));
    c.add(c.row(0, Action::Kill));
    let before = c.bytes();
    let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args([
            "--exact",
            "recover::tests::crash_between_rows_never_publishes_a_prefix_and_retry_succeeds",
        ])
        .env(
            "MIKIRI_TEST_CRASH_AFTER_STAGED_ROW",
            c.args.journal.as_ref().expect("journal"),
        )
        .status()
        .expect("crash");
    assert_eq!(status.code(), Some(81));
    assert_eq!(before, c.bytes());
    c.apply(Vec::new()).expect("retry");
    assert_eq!(c.check(0).len(), 4);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]
    #[test]
    fn recovery_is_all_or_none_and_pnl_equals_broker_fills(
        n in 1_i64..1000, extra in -1_i64..=1, a in 80000_i64..120000, b in 80000_i64..120000,
        reverse in any::<bool>(), unconfirmed in any::<bool>(),
    ) {
        let c = Case::new();
        c.add(c.row(0, Action::Declare));
        c.add(c.row(0, Action::Kill));
        let before = c.bytes();
        let mut entry = activity(12,ENTRY,"FinalFill",1000);
        entry["ExecutionPrice"] = json!(100);
        entry["ActivityTime"] = json!("2098-01-01T12:00:01Z");
        let mut x = activity(20,"","FinalFill",n);
        let mut y = activity(21,"","FinalFill",1000-n+extra);
        x["ExecutionPrice"] = json!(Milli(a));
        y["ExecutionPrice"] = json!(Milli(b));
        if reverse { x["BuySell"] = json!("Buy"); }
        if unconfirmed { y["SubStatus"] = json!("Requested"); }
        let result = c.apply(vec![x,entry,y]);
        prop_assert_eq!(result.is_ok(),extra == 0 && !reverse && !unconfirmed);
        if result.is_ok() {
            c.check((a-100000)*n+(b-100000)*(1000-n));
        } else {
            prop_assert_eq!(before,c.bytes());
        }
    }
}

#[test]
fn refuses_entry_rounding_that_would_corrupt_realized_pnl() {
    let c = Case::new();
    c.add(c.row(0, Action::Declare));
    let mut first = activity(12, ENTRY, "PartialFill", 500);
    first["Amount"] = json!(1000);
    first["ActivityTime"] = json!("2098-01-01T12:00:01Z");
    let mut second = activity(12, ENTRY, "FinalFill", 500);
    second["LogId"] = json!("113");
    second["Amount"] = json!(1000);
    second["FilledAmount"] = json!(1000);
    second["ActivityTime"] = json!("2098-01-01T12:00:02Z");
    second["ExecutionPrice"] = json!(101.235);
    let close = activity(20, "", "FinalFill", 1000);
    assert!(
        c.apply(vec![first.clone(), second.clone(), close.clone()])
            .is_err()
    );
    second["ExecutionPrice"] = json!(101.236);
    c.apply(vec![first, second, close]).expect("exact basis");
    c.check(-1000);
}

#[test]
fn multiple_kill_dates_resume_once_per_leg_on_the_latest_kill_date() {
    let c = Case::new();
    c.add(c.row(0, Action::Kill));
    let mut later = entry_intent(&c.plan, &c.plan.legs[0], NOW).expect("later");
    later.action = Action::Kill;
    later.status = Status::Killed;
    later.side = None;
    c.add(later);
    c.apply(vec![]).expect("recover");
    let rows = c.check(0);
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[2].tokyo_date, "2098-01-02");
}

#[test]
fn confirmation_requires_exact_word_and_a_complete_line() {
    for text in [
        "",
        "RECOVER",
        "recover\n",
        " RECOVER\n",
        "RECOVER \n",
        "YES\n",
    ] {
        assert!(confirmation(text.as_bytes()).is_err());
    }
    assert!(confirmation("RECOVER\n".as_bytes()).is_ok());
}

fn recorded_entry() -> Value {
    let mut entry = activity(10, ENTRY, "FinalFill", 1000);
    entry["ExecutionPrice"] = json!(100);
    entry["ActivityTime"] = json!("2098-01-01T12:00:00Z");
    entry
}

#[test]
fn review_history_requires_every_recorded_fill_including_its_time() {
    for entry in [None, Some("2098-01-01T12:00:01Z")] {
        let c = Case::new();
        c.add(c.row(0, Action::Entry));
        let mut rows = vec![activity(20, "", "FinalFill", 1000)];
        if let Some(at) = entry {
            let mut wrong = recorded_entry();
            wrong["ActivityTime"] = json!(at);
            rows.push(wrong);
        }
        assert!(
            c.apply(rows).is_err(),
            "missing or mismatched entry accepted"
        );
    }
}

fn dispatched_entry(c: &Case) -> Row {
    let mut entry = c.row(0, Action::Declare);
    entry.reason = Some("reserved".into());
    entry.units = None;
    c.add(entry.clone());
    let mut marker = entry.clone();
    marker.units = Some(1000);
    marker.correction_of = Some(ENTRY.into());
    marker.reason = Some("entry_dispatch".into());
    c.add(marker);
    entry
}

#[test]
fn empty_history_after_blocked_dispatch_allows_resume() {
    for reason in ["not_sent", "rejected"] {
        let c = Case::new();
        let mut entry = dispatched_entry(&c);
        entry.action = Action::Entry;
        entry.side = None;
        entry.status = Status::Skipped;
        entry.reason = Some(reason.into());
        c.add(entry);
        c.add(c.row(0, Action::Kill));
        c.apply(vec![]).expect("definitive entry outcome");
        let rows = c.check(0);
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[4].action, Action::Resume);
    }
}

#[test]
fn empty_history_after_unresolved_dispatch_identifies_order_to_check() {
    let c = Case::new();
    dispatched_entry(&c);
    c.add(c.row(0, Action::Kill));
    let error = c.apply(vec![]).expect_err("unresolved dispatch");
    assert!(
        error.to_string().contains(&format!(
            "check SIM broker orders and fills for leg=A event_date=2098-01-01 order_reference={ENTRY}"
        )),
        "{error}"
    );
}

#[test]
fn empty_history_after_recorded_fill_refuses() {
    let c = Case::new();
    c.add(c.row(0, Action::Entry));
    c.add(c.row(0, Action::Kill));
    let error = c.apply(vec![]).expect_err("missing recorded fill");
    assert!(
        error.to_string().contains("recorded order missing"),
        "{error}"
    );
}

#[tokio::test]
async fn review_unfiltered_last_checks_every_page_for_missing_references() {
    for key in [ENTRY, EXIT, STOP] {
        let c = Case::new();
        let data = if key == ENTRY {
            c.add(c.row(0, Action::Declare));
            vec![]
        } else {
            c.add(c.row(0, Action::Entry));
            c.exit(key, false);
            vec![recorded_entry(), activity(20, "", "FinalFill", 1000)]
        };
        let mut earlier = activity(24, "", "Expired", 1000);
        earlier["ActivityTime"] = json!("2097-12-31T23:00:00Z");
        let server = Server {
            history: vec![
                json!({"Data":[activity(25,key,"Cancelled",1000)],"__count":2}),
                json!({"Data":[earlier],"__count":2,"__next":"/cs/v1/audit/orderactivities?EntryType=Last&$skip=1"}),
                json!({"Data":data,"__count":data.len()}),
            ],
            ..Default::default()
        };
        let error = run_server(&c, server).await.expect_err("unfiltered match");
        assert!(
            error.to_string().contains("reference found in unfiltered"),
            "{error}"
        );
    }
}

#[tokio::test]
async fn review_legacy_missing_requires_independent_last_request() {
    let c = Case::new();
    c.add(c.row(0, Action::Declare));
    let trace = run_server(&c, Server::default())
        .await
        .expect("both absent");
    assert_eq!(trace[4], "GET /cs/v1/audit/orderactivities?EntryType=Last");
    c.check(0);
}

#[test]
fn review_same_day_kill_after_resume_is_durable_and_recoverable() {
    use saxo_node::forward_control::{Control, evaluate};
    let c = Case::new();
    let j = c.journal();
    let time = START + time::Duration::minutes(30);
    let check = |state: &Replay| {
        evaluate(
            &c.plan,
            &j,
            &state.input(time, "A", None, None, &c.plan),
            &c.args.kill,
            None,
        )
        .expect("control")
    };
    let mut state = Replay::empty(Environment::Sim);
    for round in 1..=3 {
        fs::write(&c.args.kill, "kill").expect("kill");
        assert_eq!(check(&state), Control::Killed);
        fs::remove_file(&c.args.kill).expect("remove");
        state = j.replay(&Default::default()).expect("replay");
        assert_eq!(check(&state), Control::Killed, "restart after kill {round}");
        assert_eq!(j.read().expect("rows").len(), round * 4 - 2);
        c.apply(vec![]).expect("recover");
        state = j.replay(&Default::default()).expect("resumed");
        assert_eq!(check(&state), Control::Continue);
        ForwardState::prepare(&c.plan, &j, &state, 0, time, &c.args.kill).expect("restart");
    }
}

#[test]
fn review_clock_skew_requires_identity_and_stops_at_five_seconds() {
    for (at, units, ok) in [
        ("2098-01-01T11:59:55Z", Some(1000), true),
        ("2098-01-01T11:59:54.999Z", Some(1000), false),
        ("2098-01-01T11:59:55Z", None, false),
        ("2098-01-01T11:59:55Z", Some(999), false),
    ] {
        let c = Case::new();
        let mut row = c.row(0, Action::Declare);
        row.units = units;
        c.add(row);
        let mut entry = recorded_entry();
        entry["ActivityTime"] = json!(at);
        assert_eq!(
            c.apply(vec![entry, activity(20, "", "FinalFill", 1000)])
                .is_ok(),
            ok
        );
        if ok {
            c.check(1_234_000);
        }
    }
}

#[test]
fn review_expired_plan_recovery_only() {
    let c = Case::new();
    let path = c.args.plan.as_ref().expect("path");
    let later = datetime!(2098-01-04 12:00 UTC);
    assert_eq!(
        Plan::read(path, later).expect_err("expired"),
        "expired plan"
    );
    let mut out = Vec::new();
    let plan = recovery_plan(&c.args, later, &mut out).expect("recover expired plan");
    assert!(
        String::from_utf8(out)
            .expect("warning")
            .contains("plan expired on 2098-01-03")
    );
    c.add(c.row(0, Action::Kill));
    let work = Work::load(&c.args, &plan).expect("load").expect("work");
    let evidence = broker::synthetic(&work, vec![], later).expect("audit");
    work.apply(&evidence, |_| Ok(())).expect("recover");
    c.check(0);
}

#[test]
fn review_confirmation_shows_order_and_interval() {
    let c = Case::new();
    c.add(c.row(0, Action::Entry));
    let w = c.work();
    let e = broker::synthetic(
        &w,
        vec![recorded_entry(), activity(20, "", "FinalFill", 1000)],
        NOW,
    )
    .expect("audit");
    let mut out = Vec::new();
    let before = c.bytes();
    assert!(
        w.apply(&e, |rows| {
            table(&mut out, rows, &e)?;
            bail!("decline")
        })
        .is_err()
    );
    assert_eq!(before, c.bytes());
    let table = String::from_utf8(out).expect("table");
    for expected in [
        "side",
        "status",
        "realized_pnl_jpy",
        "order_id",
        "Sell",
        "filled",
        "1234.000",
        " 20 ",
        "2098-01-01T00:00:00Z",
        "2098-01-02T11:00:00Z",
        "broker_orders=2",
    ] {
        assert!(table.contains(expected), "{expected} missing from {table}");
    }
    assert!(!table.contains("synthetic-"));
}

#[test]
fn review_another_kill_after_aggregate_manual_close_checks_recorded_executions() {
    let c = Case::new();
    c.add(c.row(0, Action::Entry));
    c.add(c.row(0, Action::Kill));
    let data = vec![
        recorded_entry(),
        activity(20, "", "FinalFill", 300),
        activity(21, "", "FinalFill", 700),
    ];
    c.apply(data.clone()).expect("manual close");
    c.add(c.row(0, Action::Kill));
    assert!(c.apply(data[..2].to_vec()).is_err());
    let mut mismatch = data.clone();
    mismatch[1]["ExecutionPrice"] = json!(101.235);
    assert!(c.apply(mismatch).is_err());
    c.apply(data).expect("second recovery");
    c.check(1_234_000);
}

#[test]
fn review_midnight_query_includes_early_matching_order() {
    let c = Case::new();
    let mut declaration = c.row(0, Action::Declare);
    declaration.recorded_at = "2098-01-01T00:00:01Z".into();
    declaration.declared_at = Some(declaration.recorded_at.clone());
    c.add(declaration);
    let mut order = activity(10, ENTRY, "Rejected", 1000);
    order["ActivityTime"] = json!("2097-12-31T23:59:56Z");
    c.apply(vec![order]).expect("skew at midnight");
    c.check(0);
}

#[tokio::test]
async fn review_dispatch_with_nonempty_history_requires_independent_absence() {
    let c = Case::new();
    let mut marker = c.row(0, Action::Declare);
    c.add(marker.clone());
    marker.correction_of = Some(ENTRY.into());
    marker.reason = Some("entry_dispatch".into());
    c.add(marker);
    let unrelated = activity(24, "", "Expired", 1000);
    let server = Server {
        history: vec![
            json!({"Data":[activity(20,ENTRY,"FinalFill",1000)],"__count":1}),
            json!({"Data":[unrelated],"__count":1}),
        ],
        ..Default::default()
    };
    let err = run_server(&c, server).await.expect_err("dispatch found");
    assert!(err.to_string().contains("reference found in unfiltered"));
}
