//! Interactive SIM journal repair. No execution client or LiveNode is built.
mod broker;
mod proposal;
#[cfg(test)]
mod tests;

use super::{AccountKey, AppKey, Args, Outcome, forward_strategy, get_runtime, login};
use anyhow::{Context, bail, ensure};
use forward::{
    decide::OrderState,
    journal::{Action, Environment, Journal, Milli, Row, Side, Status},
    plan::Plan,
    replay::Replay,
};
use saxo::http::SimReader;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{IsTerminal, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::Path,
};
use tempfile::NamedTempFile;
use time::{
    Date, OffsetDateTime, UtcOffset,
    format_description::well_known::{Iso8601, Rfc3339},
};

const CLOCK_SKEW: time::Duration = time::Duration::seconds(5);

fn parse_time(s: &str) -> anyhow::Result<OffsetDateTime> {
    OffsetDateTime::parse(s, &Rfc3339).context("invalid timestamp")
}

fn check_halt(args: &Args, plan: &Plan, state: &Replay) -> anyhow::Result<()> {
    ensure!(
        !state.halted && !args.halt.as_ref().map_or(Ok(false), |p| p.try_exists())?,
        "halt active, separate human decision required"
    );
    ensure!(
        i128::from(plan.base_capital_milli) + i128::from(state.realized_milli)
            > i128::from(plan.halt_threshold_milli),
        "loss threshold reached"
    );
    Ok(())
}

fn unresolved(rows: &[Row]) -> impl Iterator<Item = &Row> {
    rows.iter().filter(|d| {
        d.action == Action::Declare
            && d.status == Status::Scheduled
            && d.side.is_some()
            && d.correction_of.is_none()
            && !rows.iter().any(|r| {
                r.idem_key == d.idem_key
                    && r.correction_of.is_none()
                    && matches!(
                        r.action,
                        Action::Entry | Action::Exit | Action::StopExit | Action::ManualClose
                    )
            })
    })
}

fn resolved(state: &Replay, rows: &[Row]) -> bool {
    !state.killed
        && !state.halted
        && state.positions.is_empty()
        && state
            .orders
            .iter()
            .all(|o| matches!(o.state, OrderState::Done | OrderState::Refused))
        && state
            .cancellations
            .iter()
            .all(|c| c.state == OrderState::Done)
        && unresolved(rows).next().is_none()
}

fn active_kills(rows: &[Row]) -> impl Iterator<Item = &Row> {
    let start = rows
        .iter()
        .rposition(|r| r.action == Action::Resume && r.correction_of.is_none())
        .map_or(0, |i| i + 1);
    rows[start..]
        .iter()
        .filter(|r| r.action == Action::Kill && r.correction_of.is_none())
}

fn start_time(plan: &Plan, state: &Replay, rows: &[Row]) -> anyhow::Result<OffsetDateTime> {
    let mut first = None;
    for row in unresolved(rows)
        .chain(active_kills(rows))
        .chain(rows.iter().filter(|r| {
            r.action == Action::Entry
                && state
                    .positions
                    .iter()
                    .any(|p| p.leg == r.leg && p.event_date.to_string() == r.tokyo_date)
        }))
    {
        let date = Date::parse(&row.tokyo_date, &Iso8601::DATE)?;
        let mut at = date
            .midnight()
            .assume_offset(plan.utc_offset)
            .to_offset(UtcOffset::UTC);
        for t in [
            Some(&row.recorded_at),
            row.declared_at.as_ref(),
            row.fill_time.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            at = at.min(parse_time(t)?.to_offset(UtcOffset::UTC));
        }
        // A broker event can precede the local declaration, including at
        // midnight. Widen the GET itself instead of accepting out-of-range data.
        if row.action == Action::Declare {
            at = at.min(
                parse_time(&row.recorded_at)?
                    .to_offset(UtcOffset::UTC)
                    .checked_sub(CLOCK_SKEW)
                    .context("invalid declaration time")?,
            );
        }
        first = Some(first.map_or(at, |prev: OffsetDateTime| prev.min(at)));
    }
    first.context("unresolved journal without a recoverable declaration")
}

fn recovery_plan(args: &Args, now: OffsetDateTime, mut out: impl Write) -> anyhow::Result<Plan> {
    let plan = Plan::read_for_recovery(args.plan.as_deref().context("missing plan")?)
        .map_err(|_| anyhow::anyhow!("invalid plan"))?;
    if plan.expires < now.to_offset(plan.utc_offset).date() {
        writeln!(
            out,
            "Warning: plan expired on {}. SIM journal recovery only.",
            plan.expires
        )?;
    }
    Ok(plan)
}

pub(super) fn run(args: &Args) -> Outcome {
    let _supervisor = forward_strategy::lock(args, ".serve.lock")
        .map_err(|_| (6, "recover: serve lock unavailable".into()))?;
    let _journal = forward_strategy::lock_journal(args)
        .map_err(|_| (6, "recover: journal lock unavailable".into()))?;
    let plan = recovery_plan(args, OffsetDateTime::now_utc(), std::io::stderr().lock())
        .map_err(|_| (6, "recover: cannot load recovery plan".into()))?;
    // Require an actual operator even if stdin contains the exact word.
    if !std::io::stdin().is_terminal() {
        return Err((6, "recover: terminal stdin required".into()));
    }
    let result = get_runtime().block_on(async {
        let Some(work) = Work::load(args, &plan)? else {
            diagnostic!("nothing to recover (checked journal only, broker was not queried)");
            return Ok(());
        };
        let app =
            AppKey::from_file(&args.app).map_err(|_| anyhow::anyhow!("invalid app key file"))?;
        let account = AccountKey::from_file(&args.account)
            .map_err(|_| anyhow::anyhow!("invalid account key file"))?;
        let session = login(args, app)
            .await
            .map_err(|_| anyhow::anyhow!("SIM login failed"))?;
        let reader = SimReader::new(session)?;
        let evidence = tokio::time::timeout(
            std::time::Duration::from_secs(args.timeout),
            broker::collect(
                reader,
                &account.0,
                &work.rows,
                work.from,
                OffsetDateTime::now_utc,
            ),
        )
        .await
        .context("broker reads timed out")??;
        work.apply(&evidence, |rows| confirm(rows, &evidence))
    });
    result.map_err(|e: anyhow::Error| (6, format!("recover: {e}")))?;
    if args.kill.try_exists().unwrap_or(true) {
        diagnostic!(
            "Kill file still blocks the engine. Remove it yourself only after checking the broker and journal."
        );
    }
    Ok(())
}

fn table(mut out: impl Write, rows: &[Row], evidence: &broker::Evidence) -> anyhow::Result<()> {
    writeln!(
        out,
        "SIM recovery  {} to {}  broker_orders={}",
        evidence.from.format(&Rfc3339)?,
        evidence.until.format(&Rfc3339)?,
        evidence.orders.len()
    )?;
    writeln!(
        out,
        "leg  date  action  side  status  units  price  realized_pnl_jpy_ex_swap  order_id  reason"
    )?;
    let money = |v: Option<Milli>| -> anyhow::Result<String> {
        Ok(v.as_ref()
            .map(serde_json::to_string)
            .transpose()?
            .unwrap_or_else(|| "-".into()))
    };
    for row in rows {
        let broker = evidence.orders.iter().find(|(_, order)| {
            order.reference == row.idem_key
                && matches!(row.action, Action::Entry | Action::Exit | Action::StopExit)
        });
        let side = row.side.or_else(|| broker.map(|(_, order)| order.side));
        let id = row
            .order_id
            .as_deref()
            .or_else(|| broker.map(|(id, _)| id.as_str()));
        writeln!(
            out,
            "{}  {}  {}  {}  {}  {}  {}  {}  {}  {}",
            row.leg,
            row.tokyo_date,
            serde_json::to_string(&row.action)?.trim_matches('"'),
            match side {
                Some(Side::Buy) => "Buy",
                Some(Side::Sell) => "Sell",
                None => "-",
            },
            serde_json::to_string(&row.status)?.trim_matches('"'),
            row.units.map_or_else(|| "-".into(), |n| n.to_string()),
            money(row.fill_price)?,
            money(row.realized_pnl_jpy_ex_swap)?,
            id.unwrap_or("-"),
            row.reason.as_deref().unwrap_or("-")
        )?;
    }
    Ok(())
}

fn confirm(rows: &[Row], evidence: &broker::Evidence) -> anyhow::Result<()> {
    let mut out = std::io::stderr().lock();
    table(&mut out, rows, evidence)?;
    write!(
        out,
        "Check the SIM account and fills. Type RECOVER to commit: "
    )?;
    out.flush()?;
    confirmation(std::io::stdin().lock())
}

fn confirmation(mut input: impl std::io::BufRead) -> anyhow::Result<()> {
    let mut line = String::new();
    input.read_line(&mut line)?;
    ensure!(line == "RECOVER\n", "confirmation refused");
    Ok(())
}

struct Work<'a> {
    args: &'a Args,
    plan: &'a Plan,
    path: &'a Path,
    before: Vec<u8>,
    rows: Vec<Row>,
    initial: Replay,
    from: OffsetDateTime,
}

impl<'a> Work<'a> {
    fn load(args: &'a Args, plan: &'a Plan) -> anyhow::Result<Option<Self>> {
        ensure!(
            plan.instrument_id == "USD/JPY.SAXO",
            "unsupported recovery instrument"
        );
        let path = args.journal.as_deref().context("missing journal")?;
        let meta = path
            .symlink_metadata()
            .context("recovery requires an existing journal")?;
        ensure!(
            meta.is_file() && meta.nlink() == 1,
            "journal must be a regular file with no aliases"
        );
        let before = fs::read(path)?;
        let journal = Journal::new(path, Environment::Sim, plan, Default::default());
        let rows = journal
            .read()
            .map_err(|_| anyhow::anyhow!("invalid journal"))?;
        let state =
            forward_strategy::replay(&journal, &rows, None).context("invalid journal replay")?;
        check_halt(args, plan, &state)?;
        if resolved(&state, &rows) {
            return Ok(None);
        }
        ensure!(state.positions.len() <= 1, "multiple open legs");
        let from = start_time(plan, &state, &rows)?;
        Ok(Some(Self {
            args,
            plan,
            path,
            before,
            rows,
            initial: state,
            from,
        }))
    }

    fn apply(
        &self,
        evidence: &broker::Evidence,
        approve: impl FnOnce(&[Row]) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let parent = self
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let directory = File::open(parent)?;
        let mut staged = NamedTempFile::new_in(parent)?;
        staged
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
        staged.write_all(&self.before)?;
        let journal = Journal::new(
            staged.path(),
            Environment::Sim,
            self.plan,
            Default::default(),
        );
        let digest: String = Sha256::digest(&evidence.bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        proposal::append(self, &journal, evidence, &digest)?;
        let rows = journal.read().map_err(anyhow::Error::msg)?;
        let state = journal
            .replay(&Default::default())
            .map_err(anyhow::Error::msg)?;
        ensure!(
            resolved(&state, &rows),
            "proposal still has unresolved orders or cancellations"
        );
        saxo_node::forward_state::broker_matches(&state.positions, 0)?;
        check_halt(self.args, self.plan, &state)?;
        ensure!(rows.len() > self.rows.len(), "no safe recovery proposal");
        staged.as_file().sync_all()?;
        approve(&rows[self.rows.len()..])?;
        check_halt(self.args, self.plan, &state)?;
        ensure!(
            fs::read(self.path)? == self.before,
            "journal changed during confirmation"
        );

        // Publish durable evidence first. A crash can leave an unreferenced
        // evidence file, but never a journal pointing to a partial file.
        let path = parent.join(format!("recover-{digest}.json"));
        let mut file = NamedTempFile::new_in(parent)?;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
        file.write_all(&evidence.bytes)?;
        file.as_file().sync_all()?;
        if let Err(err) = file.persist_noclobber(&path) {
            let meta = path.symlink_metadata()?;
            ensure!(
                err.error.kind() == std::io::ErrorKind::AlreadyExists
                    && meta.is_file()
                    && meta.mode() & 0o7777 == 0o600
                    && fs::read(&path)? == evidence.bytes,
                "evidence collision"
            );
        }
        directory.sync_all()?;
        // Both sidecar locks survive this same-directory atomic rename.
        staged
            .persist(self.path)
            .context("journal replacement failed")?;
        directory
            .sync_all()
            .context("journal replaced, directory sync failed. Check journal before retry")?;
        diagnostic!(
            "Recovered {} rows. Evidence recover-{digest}.json",
            rows.len() - self.rows.len()
        );
        Ok(())
    }
}
