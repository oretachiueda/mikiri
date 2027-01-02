use forward::journal::{Action, Journal, Row, Status};

#[derive(Debug, PartialEq, Eq)]
pub enum Resolution {
    Track,
    Filled,
    Missed,
}
pub fn reconcile_intent(
    journal: &Journal<'_>,
    declaration: &Row,
    broker_has_order: bool,
) -> anyhow::Result<Resolution> {
    anyhow::ensure!(
        declaration.action == Action::Declare
            && declaration.status == Status::Scheduled
            && declaration.side.is_some(),
        "Human: invalid declaration"
    );
    let rows = journal
        .read()
        .map_err(|e| anyhow::anyhow!("journal: {e}"))?;
    anyhow::ensure!(
        rows.iter().any(|r| r.idem_key == declaration.idem_key
            && r.action == Action::Declare
            && r.status == Status::Scheduled),
        "Human: declaration not recorded"
    );
    if rows.iter().any(|r| {
        r.idem_key == declaration.idem_key && matches!(r.status, Status::Filled | Status::Partial)
    }) {
        return Ok(Resolution::Filled);
    }
    if rows.iter().any(|r| {
        r.idem_key == declaration.idem_key && matches!(r.status, Status::Missed | Status::Skipped)
    }) {
        return Ok(Resolution::Missed);
    }
    // Legacy declarations were written before the window even for sent orders.
    // New reservations require a durable dispatch marker before submission.
    let plan = journal.plan();
    let reserved = declaration.reason.as_deref() == Some("reserved")
        && plan.legs.iter().any(|leg| {
            leg.name == declaration.leg
                && time::OffsetDateTime::parse(
                    &declaration.recorded_at,
                    &time::format_description::well_known::Rfc3339,
                )
                .is_ok_and(|t| {
                    let local = t.to_offset(plan.utc_offset);
                    local.date().to_string() == declaration.tokyo_date
                        && local.time() < leg.entry.start
                })
        });
    // A missing cache entry cannot establish that a closing POST was never sent.
    // Keep the declaration unresolved, including across another restart.
    if broker_has_order
        || !reserved
        || !declaration.idem_key.ends_with("-ENTRY-SIM")
        || rows.iter().any(|r| {
            r.idem_key == declaration.idem_key
                && (r.action == Action::Cancel || r.correction_of.is_some())
        })
    {
        return Ok(Resolution::Track);
    }
    let mut missed = declaration.clone();
    missed.recorded_at =
        time::OffsetDateTime::now_utc().format(&time::format_description::well_known::Rfc3339)?;
    missed.action = Action::Entry;
    missed.status = Status::Missed;
    missed.reason = Some("restart".into());
    missed.units = None;
    missed.side = None;
    missed.correction_of = None;
    journal
        .append(&missed)
        .map_err(|e| anyhow::anyhow!("journal: {e}"))?;
    Ok(Resolution::Missed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forward_orders::tests::{intent, plan};
    use forward::journal::{Environment, Side};

    #[test]
    fn review_restart_missing_entry_does_not_prove_non_submission() {
        let dir = tempfile::tempdir().expect("workspace");
        let plan = plan(dir.path());
        let j = Journal::new(
            dir.path().join("journal"),
            Environment::Sim,
            &plan,
            Default::default(),
        );
        let _permit = j.begin(intent()).expect("begin");
        let declaration = j.read().expect("read").remove(0);
        assert_eq!(
            reconcile_intent(&j, &declaration, false).expect("restart"),
            Resolution::Track
        );
        assert_eq!(j.read().expect("read").len(), 1);
    }

    #[test]
    fn missing_exit_on_restart_remains_unresolved() {
        let dir = tempfile::tempdir().expect("workspace");
        let plan = plan(dir.path());
        let j = Journal::new(
            dir.path().join("journal"),
            Environment::Sim,
            &plan,
            Default::default(),
        );
        let mut row = intent();
        row.action = Action::Exit;
        row.idem_key = format!("{}-EXIT-SIM-2", row.event_id);
        row.reason = Some("exit_late".into());
        row.side = Some(Side::Sell);
        row.units = Some(1000);
        let _permit = j.begin(row).expect("begin");
        let declaration = j.read().expect("read").remove(0);
        assert_eq!(
            reconcile_intent(&j, &declaration, false).expect("recover"),
            Resolution::Track
        );
        assert_eq!(j.read().expect("read").len(), 1);
    }
}
