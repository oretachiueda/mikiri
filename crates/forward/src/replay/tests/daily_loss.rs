use super::*;
use time::Duration;

fn setup() -> Plan {
    let mut p = plan();
    for name in ["B", "C"] {
        let mut leg = plan().legs.remove(0);
        leg.name = name.into();
        p.legs.push(leg);
    }
    p.event_dates
        .extend([today().date(), (today() + Duration::DAY).date()]);
    p.daily_loss_limit_ppm = 75_000;
    p
}

fn today() -> OffsetDateTime {
    now() + Duration::DAY
}

fn entry(p: &Plan, state: &Replay, leg: &str, at: OffsetDateTime, bid: i64) -> Decision {
    let quote = Quote {
        bid_milli: bid,
        ask_milli: bid + 1,
        ts_event: at,
        ts_init: at,
    };
    decide::next(p, &state.input(at, leg, Some(quote), None, p))
}

fn late_exit(pnl: i64) -> Row {
    let mut r = close(pnl);
    // Midnight at the synthetic plan offset, still the previous UTC day.
    r.fill_time = Some("2098-01-01T23:00:00Z".into());
    r.recorded_at = "2098-01-02T00:01:00Z".into();
    r
}

fn leg_b(mut fill: Row) -> Row {
    fill.leg = "B".into();
    fill.event_id = "B-20980101".into();
    fill.idem_key = fill.idem_key.replacen("A-", "B-", 1);
    fill
}

#[test]
fn realized_loss_when_flat_needs_no_quote() {
    let p = setup();
    let state = evaluate(&[row(), late_exit(-75_000)], 1);
    let input = state.input(today(), "B", None, None, &p);
    assert_eq!(decide::next(&p, &input), Decision::SkippedDailyLoss);
}

#[test]
fn exact_limit_blocks_at_equality_and_one_milli_above() {
    let p = setup();
    for loss in [74_999, 75_000, 75_001] {
        let state = evaluate(&[row(), late_exit(-loss)], 1);
        let action = entry(&p, &state, "B", today(), 1000);
        if loss < 75_000 {
            assert!(matches!(
                action,
                Decision::Submit {
                    kind: Kind::Entry,
                    ..
                }
            ));
        } else {
            assert_eq!(action, Decision::SkippedDailyLoss);
        }
    }
}

#[test]
fn fractional_milli_limit_is_not_rounded() {
    let mut p = setup();
    p.base_capital_milli = 1_000_003;
    p.daily_loss_limit_ppm = 123_457;
    // Exact threshold is 123457.370371 milli.
    for loss in [123_457, 123_458] {
        let state = evaluate(&[row(), late_exit(-loss)], 1);
        let action = entry(&p, &state, "B", today(), 1000);
        if loss == 123_457 {
            assert!(matches!(action, Decision::Submit { .. }));
        } else {
            assert_eq!(action, Decision::SkippedDailyLoss);
        }
    }
}

#[test]
fn prior_profit_or_loss_changes_opening_and_only_local_fill_date_counts() {
    let p = setup();
    for pnl in [-200_000, 200_000] {
        let mut exit = close(pnl);
        exit.fill_time = Some("2098-01-01T22:59:59Z".into());
        let state = evaluate(&[row(), exit], 1);
        let input = state.input(today(), "B", None, None, &p);
        assert_eq!(
            input.opening_equity_milli,
            Some(1_000_000 + i128::from(pnl))
        );
        assert!(matches!(
            entry(&p, &state, "B", today(), 1000),
            Decision::Submit { .. }
        ));
    }
    let mut correction = late_exit(-75_000);
    correction.correction_of = Some(correction.idem_key.clone());
    let state = evaluate(&[row(), close(200_000), correction], 1);
    assert_eq!(
        state
            .input(today(), "B", None, None, &p)
            .opening_equity_milli,
        Some(1_000_000)
    );
    assert_eq!(
        entry(&p, &state, "B", today(), 1000),
        Decision::SkippedDailyLoss
    );
}

#[test]
fn carried_mark_blocks_then_skip_survives_recovery_and_restart_for_one_local_day() {
    let p = setup();
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("journal");
    let journal = Journal::new(&path, Environment::Sim, &p, HashSet::new());
    journal.append(&row()).expect("carried entry");
    let state = journal
        .replay(&HashMap::from([("A".into(), 4845)]))
        .expect("replay");
    let no_mark = state.input(today(), "B", None, None, &p);
    assert_eq!(decide::next(&p, &no_mark), Decision::Wait);
    assert_eq!(
        entry(&p, &state, "B", today(), 4845),
        Decision::SkippedDailyLoss
    );
    let skipped: Row = serde_json::from_value(json!({
        "version":1,"env":"SIM","event_id":"B-20980102","leg":"B","tokyo_date":"2098-01-02",
        "action":"entry","idem_key":"B-20980102-ENTRY-SIM","status":"skipped",
        "recorded_at":"2098-01-02T02:15:00Z","reason":"daily_loss"
    }))
    .expect("skip");
    journal.append(&skipped).expect("entry outcome");

    let restarted = Journal::new(&path, Environment::Sim, &p, HashSet::new());
    let recovered = restarted
        .replay(&HashMap::from([("A".into(), 12_345)]))
        .expect("restart");
    assert!(!recovered.halted);
    assert_eq!(entry(&p, &recovered, "B", today(), 12_345), Decision::Wait);
    assert_eq!(
        entry(&p, &recovered, "C", today() + Duration::minutes(3), 12_345),
        Decision::SkippedDailyLoss
    );
    assert!(matches!(
        entry(&p, &recovered, "A", today(), 12_345),
        Decision::Submit {
            kind: Kind::Exit,
            exit_late: true,
            ..
        }
    ));
    assert!(matches!(
        entry(&p, &recovered, "C", today() + Duration::DAY, 12_345),
        Decision::Submit {
            kind: Kind::Entry,
            ..
        }
    ));
}

#[test]
fn nonpositive_opening_even_after_recovery_requires_human() {
    let p = setup();
    for prior in [-1_000_000, -1_000_001] {
        let state = replay(
            &[row(), close(prior), leg_b(row())],
            &p,
            Environment::Sim,
            &HashMap::from([("B".into(), 20_000)]),
        )
        .expect("replay");
        assert_eq!(entry(&p, &state, "C", today(), 20_000), Decision::Human);
    }
}

proptest::proptest! {
    #[test]
    fn entry_requires_strictly_less_loss_than_limit(
        prior in -300_000_i64..300_001,
        realized in -150_000_i64..150_001,
        bid in 1000_i64..25_000,
        ppm in 1_i64..250_000,
        short in proptest::bool::ANY,
    ) {
        let mut p = setup();
        p.daily_loss_limit_ppm = ppm;
        let mut open = row();
        open.event_id = "A-20980102".into();
        open.tokyo_date = today().date().to_string();
        open.idem_key = "A-20980102-ENTRY-SIM".into();
        open.recorded_at = "2098-01-02T03:11:00+01:00".into();
        open.fill_time = Some(open.recorded_at.clone());
        if short { open.side = Some(Side::Sell); }
        let rows = [row(), close(prior), leg_b(row()), leg_b(late_exit(realized)), open];
        let state = replay(&rows, &p, Environment::Sim, &HashMap::from([("A".into(), bid)])).expect("replay");
        let action = entry(&p, &state, "C", today(), bid);
        let loss = -realized + (12_345 - bid) * if short { -10 } else { 10 };
        let first_blocked = ((1_000_000 + prior) * ppm + 999_999) / 1_000_000;
        let sent = matches!(action, Decision::Submit { kind: Kind::Entry, .. });
        proptest::prop_assert_eq!(sent, loss < first_blocked);
    }
}
