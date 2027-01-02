use super::*;
use broker::{Evidence, Fill, Order};
use saxo_node::forward_fills::{FillContext, FillTotals, Terminal};
use std::collections::HashMap;

fn fill_row(
    intent: Row,
    action: Action,
    requested: i64,
    terminal: Terminal,
    fills: &[Fill],
    rows: &[Row],
    digest: &str,
) -> anyhow::Result<Row> {
    let last = fills.last().context("missing fills")?;
    let entry = rows.iter().rev().find(|r| {
        r.event_id == intent.event_id && r.action == Action::Entry && r.fill_price.is_some()
    });
    let mut totals = FillTotals::new(requested)?;
    for fill in fills {
        ensure!(fill.side == last.side, "mixed fill directions");
        if action != Action::Entry {
            let at = entry
                .and_then(|r| r.fill_time.as_deref())
                .context("missing entry for close")?;
            ensure!(
                fill.time > parse_time(at)?,
                "close not strictly after entry"
            );
        }
        totals.add(fill.units, fill.price)?;
    }
    if action == Action::Entry {
        exact_basis(fills, totals.average()?)?;
    }
    let context = FillContext {
        intent,
        action,
        entry_price_milli: entry.and_then(|r| r.fill_price).map(|p| p.0),
        entry_side: entry.and_then(|r| r.side),
        total_cost_milli: Some(0),
        equity_before_milli: None,
    };
    // The last execution identifies the aggregate on a multi-order manual
    // close. The evidence file preserves every constituent ID and execution.
    totals.row(
        context,
        terminal,
        last.side,
        last.id.clone(),
        last.time.format(&Rfc3339)?,
        digest.to_owned(),
    )
}

// Replay stores only a milli-price entry basis. A rounded entry would
// permanently change the realized profit and loss relative to the underlying executions.
fn exact_basis(fills: &[Fill], average: Milli) -> anyhow::Result<()> {
    let difference = fills.iter().try_fold(0_i128, |sum, f| {
        sum.checked_add(i128::from(f.price.0 - average.0) * i128::from(f.units))
    });
    ensure!(
        difference == Some(0),
        "entry average exceeds journal precision"
    );
    Ok(())
}

fn outcome(
    plan: &Plan,
    rows: &[Row],
    declaration: &Row,
    order: Option<&Order>,
    evidence: &Evidence,
    digest: &str,
) -> anyhow::Result<Row> {
    ensure!(
        matches!(
            declaration.reason.as_deref(),
            None | Some("reserved" | "exit_late")
        ) && declaration.order_id.is_none()
            && declaration.fill_time.is_none()
            && declaration.fill_price.is_none()
            && declaration.realized_pnl_jpy_ex_swap.is_none(),
        "ambiguous declaration fields"
    );
    let mut row = declaration.clone();
    let action = forward_strategy::trade_action(plan, declaration);
    let mut sent = parse_time(&row.recorded_at)?;
    if let Some(t) = &row.declared_at {
        sent = sent.max(parse_time(t)?);
    }
    let mut units = row.units;
    for marker in rows
        .iter()
        .filter(|r| r.idem_key == row.idem_key && r.correction_of.is_some())
    {
        ensure!(
            marker.action == Action::Declare
                && marker.reason.as_deref() == Some("entry_dispatch")
                && action == Action::Entry
                && marker.side == row.side
                && marker.units.is_some(),
            "ambiguous declaration correction"
        );
        sent = sent.max(parse_time(&marker.recorded_at)?);
        units = marker.units;
    }
    ensure!(
        (evidence.from..=evidence.until).contains(&sent),
        "declaration outside activity coverage"
    );
    row.action = action;
    row.status = Status::Skipped;
    row.recorded_at = evidence.until.format(&Rfc3339)?;
    row.source_sha256 = Some(digest.into());
    row.reason = Some(
        if let Some(order) = order {
            ensure!(
                (order.first >= sent
                    || (units == Some(order.requested) && sent - order.first <= CLOCK_SKEW))
                    && Some(order.side) == row.side
                    && units.is_none_or(|n| n == order.requested),
                "order does not match declaration"
            );
            if !order.fills.is_empty() {
                let terminal = match order.status.as_str() {
                    "FinalFill" => Terminal::Filled,
                    "Cancelled" | "Rejected" => Terminal::Canceled,
                    "Expired" | "DoneForDay" => Terminal::Expired,
                    _ => bail!("unresolved fill"),
                };
                return fill_row(
                    declaration.clone(),
                    action,
                    order.requested,
                    terminal,
                    &order.fills,
                    rows,
                    digest,
                );
            }
            match order.status.as_str() {
                "Cancelled" => "canceled",
                "Expired" | "DoneForDay" => "expired",
                "Rejected" => "rejected",
                _ => bail!("unresolved order"),
            }
        } else {
            ensure!(
                evidence.absent.contains(&declaration.idem_key),
                "independent absence check required"
            );
            ensure!(
                evidence.until - sent >= time::Duration::minutes(10),
                "broker absence requires ten minutes since declaration or dispatch"
            );
            if action == Action::Entry {
                row.status = Status::Missed;
                "not_found_at_broker"
            } else {
                "not_sent_not_found_at_broker"
            }
        }
        .into(),
    );
    row.units = None;
    row.side = None;
    Ok(row)
}

fn classify<'a>(
    work: &Work<'_>,
    evidence: &'a Evidence,
) -> anyhow::Result<(HashMap<&'a str, &'a Order>, Vec<Fill>)> {
    let rows = &work.rows;
    let mut own = HashMap::new();
    let mut manual = Vec::new();
    // Validate in the journal-to-broker direction too. A matching page
    // count alone says nothing about the server's interpretation of dates.
    let mut verified = std::collections::HashSet::new();
    let mut recorded_manual = Vec::new();
    let interval = evidence.from..=evidence.until;
    for (index, row) in rows.iter().enumerate() {
        let time = parse_time(row.fill_time.as_deref().unwrap_or(&row.recorded_at))?;
        if !interval.contains(&time) {
            continue;
        }
        if evidence.orders.is_empty() && row.reason.as_deref() == Some("entry_dispatch") {
            // Dispatch is recorded before the final pre-POST checks.
            ensure!(
                rows[index + 1..].iter().any(|r| {
                    r.idem_key == row.idem_key
                        && r.action == Action::Entry
                        && r.correction_of.is_none()
                        && r.status == Status::Skipped
                        && matches!(r.reason.as_deref(), Some("not_sent" | "rejected"))
                }),
                "empty broker history after dispatch: check SIM broker orders and fills for leg={} event_date={} order_reference={}",
                row.leg,
                row.tokyo_date,
                row.idem_key
            );
        }
        let Some(id) = &row.order_id else { continue };
        let order = evidence
            .orders
            .get(id)
            .context("recorded order missing from broker history")?;
        if row.action == Action::ManualClose {
            recorded_manual.push((time, row));
            continue;
        }
        ensure!(
            row.fill_price.is_some()
                && row.idem_key == order.reference
                && row.side == Some(order.side)
                && row.units == Some(order.fills.iter().map(|f| f.units).sum())
                && order.fills.last().is_some_and(|f| f.time == time)
                && (row.status == Status::Filled) == (order.status == "FinalFill"),
            "broker conflicts with recorded fill"
        );
        let mut totals = FillTotals::new(order.requested)?;
        for fill in &order.fills {
            totals.add(fill.units, fill.price)?;
        }
        let average = totals.average()?;
        if row.action == Action::Entry
            && work
                .initial
                .positions
                .iter()
                .any(|p| p.leg == row.leg && p.event_date.to_string() == row.tokyo_date)
        {
            exact_basis(&order.fills, average)?;
        }
        ensure!(
            row.fill_price == Some(average),
            "broker price conflicts with journal"
        );
        if row.action != Action::Entry {
            verify_close(row, rows, &order.fills)?;
        }
        verified.insert(id);
    }
    for (id, order) in &evidence.orders {
        let key = order.reference.as_str();
        if verified.contains(id) {
            continue;
        } else if rows
            .iter()
            .any(|r| r.action == Action::Declare && r.idem_key == key)
        {
            if unresolved(rows).any(|r| r.idem_key == key) {
                ensure!(
                    own.insert(key, order).is_none(),
                    "duplicate order reference"
                );
            } else {
                ensure!(
                    order.fills.is_empty(),
                    "extra broker fill for resolved declaration"
                );
            }
        } else {
            ensure!(
                !key.contains("-ENTRY-SIM")
                    && !key.contains("-EXIT-SIM")
                    && !rows.iter().any(|r| r.idem_key == key),
                "unrecognized engine reference"
            );
            manual.extend(order.fills.iter().cloned());
        }
    }
    manual.sort_by_key(|f| f.time);
    // A prior manual close stores the last order ID and aggregate execution
    // values. Consume its complete chronological prefix exactly once.
    recorded_manual.sort_by_key(|(at, _)| *at);
    for (time, row) in recorded_manual {
        let end = manual.partition_point(|f| f.time <= time);
        verify_close(row, rows, &manual[..end])?;
        manual.drain(..end);
    }
    Ok((own, manual))
}

fn verify_close(row: &Row, rows: &[Row], fills: &[Fill]) -> anyhow::Result<()> {
    let rebuilt = fill_row(
        row.clone(),
        row.action,
        row.units.context("missing recorded quantity")?,
        Terminal::Filled,
        fills,
        rows,
        row.source_sha256.as_deref().context("missing source")?,
    )?;
    ensure!(
        rebuilt.order_id == row.order_id
            && rebuilt.fill_price == row.fill_price
            && parse_time(
                rebuilt
                    .fill_time
                    .as_deref()
                    .context("missing broker time")?
            )? == parse_time(row.fill_time.as_deref().context("missing journal time")?)?
            && rebuilt.realized_pnl_jpy_ex_swap == row.realized_pnl_jpy_ex_swap,
        "broker conflicts with recorded closing executions"
    );
    Ok(())
}

fn manual_close(
    plan: &Plan,
    rows: &[Row],
    state: &Replay,
    fills: &[Fill],
    digest: &str,
) -> anyhow::Result<Row> {
    let [position] = state.positions.as_slice() else {
        bail!("manual fills require exactly one open leg")
    };
    let leg = plan
        .legs
        .iter()
        .find(|l| l.name == position.leg)
        .context("missing open leg")?;
    let mut row = saxo_node::forward_state::entry_intent(
        plan,
        leg,
        position
            .event_date
            .midnight()
            .assume_offset(plan.utc_offset),
    )?;
    let base = format!("{}-EXIT-SIM", row.event_id);
    row.idem_key = (1..=3)
        .map(|n| format!("{base}-{n}"))
        .chain([base.clone()])
        .find(|key| !state.used_keys.contains(key))
        .context("no free manual exit key")?;
    row.declared_at = None;
    row.reason = Some("kill_manual_close".into());
    row.side = Some(if position.units > 0 {
        Side::Sell
    } else {
        Side::Buy
    });
    fill_row(
        row,
        Action::ManualClose,
        position.units.checked_abs().context("position overflow")?,
        Terminal::Filled,
        fills,
        rows,
        digest,
    )
}

pub(super) fn append(
    work: &Work<'_>,
    journal: &Journal<'_>,
    evidence: &Evidence,
    digest: &str,
) -> anyhow::Result<()> {
    let (own, manual) = classify(work, evidence)?;
    let mut rows = work.rows.clone();
    for declaration in unresolved(&work.rows) {
        let row = outcome(
            work.plan,
            &rows,
            declaration,
            own.get(declaration.idem_key.as_str()).copied(),
            evidence,
            digest,
        )?;
        journal.append(&row).map_err(anyhow::Error::msg)?;
        #[cfg(test)]
        if std::env::var_os("MIKIRI_TEST_CRASH_AFTER_STAGED_ROW").is_some() {
            std::process::exit(81);
        }
        rows.push(row);
    }
    let state = forward_strategy::replay(journal, &rows, None)?;
    check_halt(work.args, work.plan, &state)?;
    if !state.positions.is_empty() || !manual.is_empty() {
        let row = manual_close(work.plan, &rows, &state, &manual, digest)?;
        journal.append(&row).map_err(anyhow::Error::msg)?;
    }
    // Restarting a killed journal on another date can record another
    // kill for the same leg. Acknowledge its most recent event once.
    let mut kills = std::collections::BTreeMap::new();
    for kill in active_kills(&work.rows) {
        ensure!(
            parse_time(&kill.recorded_at)? <= evidence.until,
            "kill after activity coverage"
        );
        kills.insert(&kill.leg, kill);
    }
    for kill in kills.into_values() {
        let mut row = kill.clone();
        ensure!(
            row.order_id.is_none() && row.fill_price.is_none() && row.units.is_none(),
            "invalid kill fields"
        );
        row.action = Action::Resume;
        row.status = Status::Scheduled;
        row.reason = Some("human_checked_broker_flat".into());
        row.recorded_at = evidence.until.format(&Rfc3339)?;
        row.source_sha256 = Some(digest.into());
        journal.append(&row).map_err(anyhow::Error::msg)?;
    }
    Ok(())
}
