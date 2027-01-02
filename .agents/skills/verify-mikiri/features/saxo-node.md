# Saxo SIM offline refusals

`saxo-node` accepts `check`, `sim-roundtrip`, `forward`, and `serve` only for SIM. These checks exercise refusals before a browser or network connection using synthetic files.

## Sub-features

- All four commands reject live, missing arguments, invalid redirects and key files with permissions other than 600.
- An existing kill file stops all four commands before login.

## How to get to it (user POV)

Run `cargo build -p saxo-node --locked`. Use only temporary synthetic files. SIM login and orders are human-run and are not part of this offline recipe.

## Driving it with the shell

```bash
python3 - <<'PY'
from pathlib import Path
import subprocess, tempfile
with tempfile.TemporaryDirectory(prefix='saxo-node-offline-') as d:
    root = Path(d)
    app, account, kill = root/'app', root/'account', root/'kill'
    app.write_text('12345678901234567890123456789012')
    account.write_text('synthetic-account')
    app.chmod(0o600)
    account.chmod(0o600)
    for verb in ('check', 'sim-roundtrip'):
        base = ['target/debug/saxo-node', verb, '--env', 'sim', '--app-key-file', str(app), '--account-key-file', str(account), '--kill-file', str(kill), '--redirect', 'http://localhost:34567/cb']
        def run(args, expected):
            result = subprocess.run(args, capture_output=True, text=True, timeout=5)
            print(f'{verb} exit={result.returncode} stdout={result.stdout!r} stderr={result.stderr!r}')
            assert result.returncode == expected and not result.stdout
        run(['target/debug/saxo-node', verb, '--env', 'live'], 2)
        run(['target/debug/saxo-node', verb], 2)
        bad = base.copy(); bad[-1] = 'https://example.com/cb'; run(bad, 2)
        app.chmod(0o644); run(base, 2); app.chmod(0o600)
        account.chmod(0o644); run(base, 2); account.chmod(0o600)
        kill.touch(); run(base, 4); kill.unlink()
        assert not list(root.glob('*.jsonl'))
print('offline-refusals-ok')
PY
```

## Forward offline refusals

Both `forward` and `serve` require the top-level plan field `daily_loss_limit_ppm`, an integer from 1 through 999999. Opening equity includes closes filled before the plan-local day. At entry, the engine compares the loss including positions marked at bid with this share of opening equity. Equality blocks. A skipped entry with reason `daily_loss` blocks further entries through local midnight, including after a restart. Exits and cancellations continue. The cumulative halt takes precedence.

Run this from the repository root after building the default binary. The recipe uses temporary files and leaves the credential paths absent so the CLI cannot authenticate.

```bash
python3 - <<'PY_FORWARD'
import fcntl
import json
from pathlib import Path
import subprocess
import tempfile

with tempfile.TemporaryDirectory(prefix="saxo-forward-offline-") as d:
    root = Path(d)
    plan, journal, kill = (root / name for name in ("plan.toml", "journal.jsonl", "kill"))
    binary = ["target/debug/saxo-node", "forward"]
    sim = binary + [
        "--env", "sim", "--plan", str(plan), "--journal", str(journal),
        "--kill-file", str(kill), "--redirect", "http://localhost:34567/cb",
        "--app-key-file", str(root / "absent-app"),
        "--account-key-file", str(root / "absent-account"),
    ]
    fixture = Path("crates/saxo-node/tests/cli.rs").read_text()
    synthetic = fixture.split('const FORWARD_PLAN: &str = r#"', 1)[1].split('"#;', 1)[0]

    def refuse(label, args, code, message):
        result = subprocess.run(args, capture_output=True, text=True, timeout=5)
        assert (result.returncode, result.stdout) == (code, ""), result
        assert message in result.stderr, result
        print(f"{label} exit={result.returncode} stderr={result.stderr.strip()}")

    refuse("LIVE", binary + ["--env", "live"], 2, "only sim is allowed")
    plan.write_text(synthetic)
    plan.chmod(0o644)
    refuse("plan mode 644", sim, 2, "plan permissions must be 600")
    plan.chmod(0o600)
    plan.write_text(synthetic.replace("daily_loss_limit_ppm = 625000\n", ""))
    refuse("missing daily limit", sim, 2, "missing field `daily_loss_limit_ppm`")
    assert not journal.exists()
    plan.write_text(synthetic.replace('expires = "2099-01-01"', 'expires = "1969-01-01"'))
    refuse("expired plan", sim, 2, "expired plan")
    plan.write_text(synthetic)
    row = {
        "version": 1, "event_id": "A-20980101", "leg": "A",
        "tokyo_date": "2098-01-01", "action": "declare", "status": "scheduled",
        "recorded_at": "2098-01-01T03:00:00Z",
    }
    mixed = "".join(
        json.dumps(dict(row, env=env, idem_key=f"A-20980101-ENTRY-{env}")) + "\n"
        for env in ("SIM", "LIVE")
    )
    journal.write_text(mixed)
    refuse("mixed journal environments", sim, 2, "invalid version or environment")
    assert journal.read_text() == mixed
    journal.unlink()
    kill.touch()
    refuse("kill file", sim, 4, "kill file present")
    kill.unlink()
    with journal.with_suffix(".jsonl.lock").open("w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        refuse("journal already locked", sim, 6, "journal lock unavailable")
    assert not journal.exists()
print("forward-offline-refusals-ok")
PY_FORWARD
```

## Serve offline refusals

`serve` keeps one SIM login in memory and starts a fresh `forward` on each event date. Both times use the plan offset. Start must precede every entry window and until must follow every exit window. The child accepts access grants on stdin with `forward --token-stdin`. Never type a token or put one on the command line.

On macOS, `serve` starts `caffeinate -i -s -w` for the lifetime of the supervisor. Closing the laptop lid or unplugging the Mac can still put it to sleep. Closing the terminal lets an active child finish with token updates and stops the supervisor before the next day. If the journal shows an open position or an order declaration without an outcome, exit 6 requires a human to check open orders and the position. Only a pre-window `reserved` declaration without an `entry_dispatch` correction can be marked missed on restart. An older declaration or a dispatch with no outcome remains unresolved even when history and positions are empty. Check with the broker before resuming.

Use absent credentials to exercise the supervisor without opening a browser. Expect exit 2 for invalid options, exit 4 for a kill file and exit 6 for a second supervisor or an unresolved order. The supervisor must leave the journal untouched and create no trading lock.

```bash
python3 - <<'PY_SERVE'
import fcntl
import json
from pathlib import Path
import subprocess
import tempfile

with tempfile.TemporaryDirectory(prefix="saxo-serve-offline-") as d:
    root = Path(d)
    plan, journal, kill = (root / name for name in ("plan.toml", "journal", "kill"))
    fixture = Path("crates/saxo-node/tests/cli.rs").read_text()
    plan.write_text(fixture.split('const FORWARD_PLAN: &str = r#"', 1)[1].split('"#;', 1)[0])
    plan.chmod(0o600)
    binary = ["target/debug/saxo-node", "serve"]
    sim = binary + [
        "--env", "sim", "--plan", str(plan), "--journal", str(journal),
        "--kill-file", str(kill), "--redirect", "http://localhost:34567/cb",
        "--app-key-file", str(root / "absent-app"),
        "--account-key-file", str(root / "absent-account"),
    ]
    start, until = ["--start", "03:00:00"], ["--until", "05:00:00"]

    def refuse(args, code, message):
        before = journal.read_bytes() if journal.exists() else None
        result = subprocess.run(args, capture_output=True, text=True, timeout=10)
        print(f"serve exit={result.returncode} stdout={result.stdout!r} stderr={result.stderr!r}")
        assert (result.returncode, result.stdout, result.stderr.strip()) == (code, "", message)
        assert (journal.read_bytes() if journal.exists() else None) == before
        assert not (root / "journal.lock").exists()

    refuse(binary + ["--env", "live"], 2, "only sim is allowed")
    refuse(sim + until, 2, "missing --start")
    refuse(sim + start, 2, "missing --until")
    refuse(sim + ["--token-stdin"], 2, "--token-stdin requires forward")
    refuse(sim + ["--start", "03:10:00"] + until, 2, "--start must be before earliest entry")
    refuse(sim + start + ["--until", "04:20:00"], 2, "--until must be after latest exit")
    kill.touch()
    refuse(sim + start + until, 4, "kill file present")
    kill.unlink()
    with (root / "journal.serve.lock").open("w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        refuse(sim + start + until, 6, "serve: journal lock unavailable")
    refuse(sim + start + until, 2, "invalid app key file")
    journal.write_text(json.dumps({
        "version": 1, "env": "SIM", "event_id": "A-20980101", "leg": "A",
        "tokyo_date": "2098-01-01", "action": "declare", "status": "scheduled",
        "idem_key": "A-20980101-ENTRY-SIM", "side": "Buy", "recorded_at": "2098-01-01T02:00:00Z",
    }) + "\n")
    refuse(sim + start + until, 6, "serve: human must check open orders and position")
print("serve-offline-refusals-ok")
PY_SERVE
```

## Forward with a fake broker

Run `cargo nextest run --locked -p forward -p saxo-node -E 'test(daily_loss)'`. In the two-leg daily loss case, expect only the first entry and exit at the fake broker, one `daily loss limit 0.0251% reached` diagnostic, and a skipped second entry. The flat day must finish successfully and replay without further writes.

The CLI tests cover LIVE refusal and invalid plan or journal preflight before login. The forward strategy tests run SIM against a loopback Saxo server with a real Nautilus LiveNode. They cover the two-leg trading day, an already completed restart, a working stop restored on restart, and a broker stop fill with zero market exit orders.

For entry, the server timestamp must reach the leg's window start. Both server and receipt timestamps must be within five seconds behind or two seconds ahead of the decision clock. With the server timestamp frozen before the window, expect `frozen server quote: missed late, broker writes=0`. These limits do not delay exits or stop cancellation.

```bash
cargo nextest run -p saxo-node -p forward -p saxo --locked
cargo test -p saxo-node --locked forward_frozen_server_quote -- --nocapture
cargo test -p saxo-node --locked forward_export_sample -- --ignored --nocapture
```

For order safety checks use the loopback broker and synthetic windows. A late exit gets 60 seconds from its declaration. A rejection can only retry after a fresh position match. An ambiguous POST or DELETE waits for order activity. A cancellation row reserves its attempts, with retries only before a DELETE could have reached the broker. A stop still unconfirmed 15 seconds after the entry fill produces one alert. If unresolved at exit, expect `Human` and code 6. Reaching `--until` with an open position also requires a human. An entry cannot pass the final HTTP guard outside its window or with a kill file present.

```bash
cargo nextest run --locked -p saxo-node -p saxo -p forward --success-output immediate -E 'test(review_) | test(order_path_) | test(regression_) | test(kill_file_during_token_wait) | test(closing_risk_never_exceeds_open_units)'
```

Only confirmed order activity changes the stop state. A requested cancel followed by a fill must produce no closing POST, including after restart. A refused DELETE triggers a fresh activity read. An unconfirmed stop price change or an unsolicited cancellation or expiry alerts once and keeps the scheduled exit. An entry unresolved for 15 seconds alerts once. A missing entry on restart waits at most 60 seconds from dispatch or until the exit window ends, whichever comes first. Human intervention messages include `open_orders` and `position_net` from the node cache.

A failed position lookup retries about once per second without spending an exit key until the window or late grace ends. A verified mismatch stops immediately. Expect one POST for the slow late close. An accepted exit with a 503 response has two POSTs including entry. A rejected exit followed by a fill has three including entry. A stop filling during an ambiguous cancel has no market exit. Zero-fill entries have one DELETE. Partial entries with unverified protection, a position mismatch, exhausted exits and an unconfirmed stop return 6.

The ignored test writes the two-leg synthetic journal to `/tmp/r82-5c-sample.jsonl`.

## Gotchas

Do not use real credentials or connect to Saxo in this recipe. Login requires macOS `open`; the SIM round trip requires separate human verification.
