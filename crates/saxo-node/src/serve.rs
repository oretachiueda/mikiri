//! SIM supervisor. The child remains the only owner of the trading session.
use crate::{AppKey, Args, Login, Outcome, forward_strategy, login, login_before_deadline};
use forward::plan::Plan;
use saxo::auth::{AccessGrant, AuthError, Refresh};
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, SystemTime},
};
use time::{Date, OffsetDateTime, Time, UtcOffset};
use tokio::{
    io::AsyncWriteExt,
    process::{Child, Command},
    signal::unix::{Signal, SignalKind, signal},
    sync::watch,
    time::sleep,
};

const POLL: Duration = Duration::from_secs(1);
const LOST: &str = "serve: login lost, a human must log in again";

struct Schedule {
    dates: VecDeque<Date>,
    offset: UtcOffset,
    expires: Date,
    start: Time,
    entry: Time,
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Wait(Date),
    Start(Date),
    Missed(Date),
    Done,
}

impl Schedule {
    fn new(plan: &Plan, start: Time, until: Time, now: OffsetDateTime) -> Outcome<Self> {
        let entry = plan
            .legs
            .iter()
            .map(|l| l.entry.start)
            .min()
            .ok_or_else(|| (2, "serve: missing legs".into()))?;
        if start >= entry {
            return Err((2, "--start must be before earliest entry".into()));
        }
        if plan.legs.iter().any(|l| until <= l.exit.end) {
            return Err((2, "--until must be after latest exit".into()));
        }
        let today = now.to_offset(plan.utc_offset).date();
        let mut dates = plan.event_dates.clone();
        dates.retain(|date| *date >= today);
        dates.sort_unstable();
        Ok(Self {
            dates: dates.into(),
            offset: plan.utc_offset,
            expires: plan.expires,
            start,
            entry,
        })
    }

    fn action(&self, now: OffsetDateTime) -> Action {
        let local = now.to_offset(self.offset);
        let Some(&date) = self.dates.front() else {
            return Action::Done;
        };
        if date > self.expires {
            Action::Done
        } else if local.date() > date || (local.date() == date && local.time() >= self.entry) {
            Action::Missed(date)
        } else if local.date() == date && local.time() >= self.start {
            Action::Start(date)
        } else {
            Action::Wait(date)
        }
    }

    fn advance(
        &mut self,
        now: OffsetDateTime,
        mut missed: impl FnMut(Date) -> Outcome,
    ) -> Outcome<Action> {
        loop {
            match self.action(now) {
                Action::Missed(date) => {
                    missed(date)?;
                    self.dates.pop_front();
                }
                action => return Ok(action),
            }
        }
    }
}

struct Pinned {
    path: PathBuf,
    hash: [u8; 32],
}

impl Pinned {
    fn read(path: &Path) -> Outcome<Self> {
        fn digest(path: &Path) -> std::io::Result<[u8; 32]> {
            let mut file = File::open(path)?;
            let mut hash = Sha256::new();
            let mut buf = [0; 16384];
            loop {
                let n = file.read(&mut buf)?;
                if n == 0 {
                    return Ok(hash.finalize().into());
                }
                hash.update(&buf[..n]);
            }
        }
        let hash = digest(path).map_err(|_| (2, "serve: cannot pin input".into()))?;
        Ok(Self {
            path: path.to_owned(),
            hash,
        })
    }

    fn verify(&self) -> Outcome {
        if Self::read(&self.path)?.hash != self.hash {
            return Err((2, "serve: executable or plan changed".into()));
        }
        Ok(())
    }
}

pub(super) struct Supervisor {
    _lock: File,
    executable: Pinned,
    plan: Pinned,
    checked: Plan,
    schedule: Schedule,
}

fn killed(path: &Path) -> Outcome {
    if path.try_exists().unwrap_or(true) {
        return Err((4, "kill file present".into()));
    }
    Ok(())
}

fn require_flat(args: &Args, plan: &Plan) -> Outcome {
    forward_strategy::ensure_flat(args, plan)
        .map_err(|_| (6, "serve: human must check open orders and position".into()))
}

fn prevent_sleep(program: &Path) -> Option<Child> {
    Command::new(program)
        .args(["-i", "-s", "-w"])
        .arg(std::process::id().to_string())
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| diagnostic!("serve: warning: cannot start caffeinate, Mac may sleep"))
        .ok()
}

impl Supervisor {
    fn next(&mut self, args: &Args, now: OffsetDateTime) -> Outcome<Action> {
        self.schedule.advance(now, |date| {
            diagnostic!("serve: missed {date}");
            require_flat(args, &self.checked)
        })
    }

    pub fn prepare(args: &Args, start: Time) -> Outcome<Self> {
        let path = args
            .plan
            .as_deref()
            .ok_or_else(|| (2, "missing --plan".into()))?;
        use std::os::unix::fs::PermissionsExt;
        let metadata = path
            .metadata()
            .map_err(|_| (2, "serve: plan unavailable".into()))?;
        if !metadata.is_file() || metadata.permissions().mode() & 0o7777 != 0o600 {
            return Err((2, "serve: plan permissions must be 600".into()));
        }
        let plan = Pinned::read(path)?;
        let checked = forward_strategy::preflight(args)
            .map_err(|e| (2, format!("serve preflight failed: {e}")))?;
        plan.verify()?;
        let until = args.until.ok_or_else(|| (2, "missing --until".into()))?;
        let schedule = Schedule::new(&checked, start, until, OffsetDateTime::now_utc())?;
        let lock = forward_strategy::lock(args, ".serve.lock")
            .map_err(|_| (6, "serve: journal lock unavailable".into()))?;
        require_flat(args, &checked)?;
        let executable = Pinned::read(
            &std::env::current_exe().map_err(|_| (2, "serve: executable unavailable".into()))?,
        )?;
        Ok(Self {
            _lock: lock,
            executable,
            plan,
            checked,
            schedule,
        })
    }

    pub async fn run(mut self, args: &Args, app: AppKey) -> Outcome {
        let mut signals = Signals::new()?;
        if self.next(args, OffsetDateTime::now_utc())? == Action::Done {
            return Ok(());
        }
        killed(&args.kill)?;
        let _wake = prevent_sleep(Path::new("/usr/bin/caffeinate"));
        let pending = login_before_deadline(
            login(args, app),
            &args.kill,
            Duration::from_secs(args.timeout),
        );
        let (login, _) = tokio::select! {
            biased;
            _ = signals.recv() => return Err((1, "serve: interrupted".into())),
            result = pending => result,
        }
        .map_err(|(code, message)| {
            if code == 3 {
                (3, LOST.into())
            } else {
                (code, message)
            }
        })?;
        diagnostic!("serve: logged in to Saxo SIM");
        let (tx, mut rx) = watch::channel(login.grant());
        let days = self.days(args, &mut rx, &mut signals, OffsetDateTime::now_utc);
        tokio::pin!(days);
        tokio::select! {
            biased;
            () = maintain(login, tx) => days.await,
            result = &mut days => result,
        }
    }

    async fn days(
        &mut self,
        args: &Args,
        rx: &mut watch::Receiver<AccessGrant>,
        signals: &mut Signals,
        now: impl Fn() -> OffsetDateTime,
    ) -> Outcome {
        let mut announced = None;
        loop {
            killed(&args.kill)?;
            if rx.is_closed() {
                return Err((3, LOST.into()));
            }
            let action = self.next(args, now())?;
            let date = match action {
                Action::Done => return Ok(()),
                Action::Wait(date) | Action::Start(date) => date,
                Action::Missed(_) => continue,
            };
            if announced != Some(date) {
                diagnostic!(
                    "serve: next start {date} {} {}",
                    self.schedule.start,
                    self.schedule.offset
                );
                announced = Some(date);
            }
            if action == Action::Start(date) && rx.borrow().valid_at(SystemTime::now()) {
                let mut command = self.forward(args)?;
                self.executable.verify()?;
                self.plan.verify()?;
                killed(&args.kill)?;
                // Recheck the wall clock after hashing, including any sleep during I/O.
                if self.schedule.action(now()) != Action::Start(date)
                    || !rx.borrow().valid_at(SystemTime::now())
                {
                    continue;
                }
                let child = command
                    .spawn()
                    .map_err(|_| (1, "serve: cannot start forward".into()))?;
                self.schedule.dates.pop_front();
                diagnostic!("serve: start {date}");
                supervise(child, rx, signals, || require_flat(args, &self.checked)).await?;
                continue;
            }
            tokio::select! {
                biased;
                _ = signals.recv() => return Err((1, "serve: interrupted".into())),
                _ = rx.changed() => {},
                () = sleep(POLL) => {},
            }
        }
    }

    fn forward(&self, args: &Args) -> Outcome<Command> {
        let mut child = Command::new(&self.executable.path);
        child
            .args(["forward", "--token-stdin", "--env", "sim", "--app-key-file"])
            .arg(&args.app)
            .arg("--account-key-file")
            .arg(&args.account)
            .arg("--redirect")
            .arg(&args.redirect)
            .arg("--kill-file")
            .arg(&args.kill)
            .arg("--plan")
            .arg(&self.plan.path)
            .arg("--journal")
            .arg(
                args.journal
                    .as_deref()
                    .ok_or_else(|| (2, "missing --journal".into()))?,
            )
            .arg("--timeout-secs")
            .arg(args.timeout.to_string())
            .arg("--out")
            .arg(&args.out)
            .arg("--until")
            .arg(
                args.until
                    .ok_or_else(|| (2, "missing --until".into()))?
                    .format(&time::macros::format_description!(
                        "[hour]:[minute]:[second]"
                    ))
                    .map_err(|_| (2, "invalid --until".into()))?,
            )
            // The terminal sends Ctrl-C to the parent. Forward it exactly once.
            .process_group(0)
            .stdin(Stdio::piped());
        if let Some(halt) = &args.halt {
            child.arg("--halt-file").arg(halt);
        }
        if args.dry_run {
            child.arg("--dry-run");
        }
        Ok(child)
    }
}

async fn maintain(mut login: Login, tx: watch::Sender<AccessGrant>) {
    let mut retrying = false;
    loop {
        let now = SystemTime::now();
        match login.refresh_at(now) {
            Refresh::Lost => break,
            Refresh::Wait => {}
            Refresh::Due => match login.renew(now).await {
                Ok(()) => {
                    if retrying {
                        diagnostic!("serve: refresh recovered");
                    }
                    retrying = false;
                    if tx.send(login.grant()).is_err() {
                        return;
                    }
                }
                Err(AuthError::Failed) => {
                    retrying = true;
                    diagnostic!("serve: refresh failed, retrying");
                }
                Err(_) => break,
            },
        }
        sleep(POLL).await;
    }
    diagnostic!("serve: refresh failed, login lost");
}

struct Signals {
    interrupt: Signal,
    terminate: Signal,
    hangup: Signal,
}

impl Signals {
    fn new() -> Outcome<Self> {
        let listen = |kind| signal(kind).map_err(|_| (1, "serve: signal setup failed".into()));
        Ok(Self {
            interrupt: listen(SignalKind::interrupt())?,
            terminate: listen(SignalKind::terminate())?,
            hangup: listen(SignalKind::hangup())?,
        })
    }

    async fn recv(&mut self) -> Option<&'static str> {
        tokio::select! {
            _ = self.interrupt.recv() => Some("-INT"),
            _ = self.terminate.recv() => Some("-TERM"),
            _ = self.hangup.recv() => None,
        }
    }
}

async fn send_grants(
    mut input: tokio::process::ChildStdin,
    rx: &mut watch::Receiver<AccessGrant>,
) -> Outcome {
    loop {
        let frame = rx
            .borrow_and_update()
            .frame()
            .map_err(|_| (1, "serve: invalid access grant".into()))?;
        input
            .write_all(&frame)
            .await
            .map_err(|_| (1, "serve: child input closed".into()))?;
        if rx.changed().await.is_err() {
            return Err((
                3,
                "serve: a human must log in again, waiting for forward".into(),
            ));
        }
    }
}

async fn supervise(
    mut child: Child,
    rx: &mut watch::Receiver<AccessGrant>,
    signals: &mut Signals,
    after_success: impl FnOnce() -> Outcome,
) -> Outcome {
    let input = child.stdin.take();
    let feed = async {
        let input = input.ok_or_else(|| (1, "serve: missing child stdin".into()))?;
        send_grants(input, rx).await
    };
    tokio::pin!(feed);
    let mut stopped = None;
    let mut interrupted = false;
    let status = loop {
        tokio::select! {
            biased;
            sig = signals.recv() => {
                interrupted = true;
                // A lost terminal stops future days but leaves today's token feed running.
                if let (Some(sig), Some(pid)) = (sig, child.id()) {
                    let sent = std::process::Command::new("/bin/kill").arg(sig).arg(pid.to_string()).status();
                    if !sent.is_ok_and(|s| s.success()) { diagnostic!("serve: signal delivery failed, waiting for forward"); }
                }
            }
            status = child.wait() => break status.map_err(|_| (1, "serve: child wait failed".into()))?,
            result = &mut feed, if stopped.is_none() => {
                if let Err((code, message)) = result {
                    diagnostic!("{message}");
                    stopped = Some(code);
                }
            }
        }
    };
    diagnostic!("serve: forward {status}");
    if !status.success() {
        return Err((
            status.code().unwrap_or(1),
            "serve: abnormal forward exit".into(),
        ));
    }
    after_success()?;
    if interrupted {
        return Err((1, "serve: interrupted".into()));
    }
    if stopped == Some(3) {
        return Err((3, LOST.into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
