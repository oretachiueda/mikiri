use super::*;
use saxo::http::SimReader;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashSet};

const HISTORY: &str = "/cs/v1/audit/orderactivities";

// Do not follow a broker-supplied URL. Take only an unambiguous numeric cursor,
// reapplying the original SIM route and time bounds on every page.
fn cursor(link: &str, route: &str, count: usize) -> anyhow::Result<String> {
    let (base, query) = link.split_once('?').context("invalid paging link")?;
    ensure!(
        [
            "",
            "https://gateway.saxobank.com/sim/openapi",
            "https://gateway.saxobank.com:443/sim/openapi"
        ]
        .iter()
        .any(|prefix| base.strip_prefix(prefix) == Some(route)),
        "unexpected paging route"
    );
    let mut found = None;
    for param in query.split('&') {
        let (key, value) = param.split_once('=').context("invalid paging parameter")?;
        let key = key
            .trim_start_matches("%24")
            .trim_start_matches('$')
            .to_ascii_lowercase();
        if matches!(key.as_str(), "skip" | "skiptoken") {
            ensure!(found.is_none() && digits(value), "invalid paging cursor");
            if key == "skip" {
                ensure!(value.parse::<usize>()? == count, "paging gap");
            }
            found = Some(format!("%24{key}={value}"));
        }
    }
    found.context("missing paging cursor")
}

async fn pages(reader: &mut SimReader, route: &str, query: &str) -> anyhow::Result<Vec<Value>> {
    let mut path = format!("{route}{query}");
    let mut rows = Vec::new();
    let mut seen = HashSet::new();
    let mut count = None;
    loop {
        ensure!(
            seen.insert(path.clone()) && seen.len() <= 100,
            "repeated or excessive paging"
        );
        let reply = reader.get(&path).await?;
        ensure!(
            reply.status == 200,
            "SIM GET {route} failed ({})",
            reply.status
        );
        let mut page: Value = serde_json::from_slice(&reply.body).context("invalid broker JSON")?;
        ensure!(
            page.get("ErrorInfo").is_none() && page.get("ErrorCode").is_none(),
            "broker error in page"
        );
        if let Some(value) = page.get("__count") {
            let n = value.as_u64().context("invalid broker count")?;
            ensure!(
                count.replace(n).is_none_or(|old| old == n),
                "changing page count"
            );
        }
        let data = page["Data"].as_array_mut().context("missing broker Data")?;
        let empty = data.is_empty();
        rows.append(data);
        // __nextPoll is for *future* updates, not a continuation of this snapshot.
        let Some(next) = page.get("__next") else {
            ensure!(
                count.is_none_or(|n| n == rows.len() as u64),
                "incomplete broker page count"
            );
            ensure!(
                route != HISTORY || count.is_some(),
                "activity coverage unconfirmed"
            );
            return Ok(rows);
        };
        ensure!(!empty && count.is_some(), "incomplete broker paging");
        let next = cursor(
            next.as_str().context("invalid paging link")?,
            route,
            rows.len(),
        )?;
        let sep = if query.is_empty() { '?' } else { '&' };
        path = format!("{route}{query}{sep}{next}");
    }
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.len() <= 32 && s.bytes().all(|b| b.is_ascii_digit())
}

fn quantity(v: &Value) -> anyhow::Result<i64> {
    let n = serde_json::from_value::<Milli>(v.clone())
        .context("invalid broker amount")?
        .0;
    ensure!(n % 1000 == 0, "fractional broker amount");
    Ok(n / 1000)
}

// The /me and audit responses can omit account fields. Without a unique
// account the absence of a reference cannot be attributed safely.
struct Account<'a> {
    key: &'a str,
    id: Option<&'a str>,
}
impl Account<'_> {
    fn matches(&self, row: &Value) -> anyhow::Result<()> {
        ensure!(
            row.get("AccountKey").is_none_or(|k| k == self.key)
                && row
                    .get("AccountId")
                    .is_none_or(|id| self.id.is_some_and(|v| id == v)),
            "ambiguous broker account"
        );
        Ok(())
    }
    fn target(&self, row: &Value) -> anyhow::Result<bool> {
        let uic = row["Uic"].as_u64().context("invalid broker instrument")?;
        let asset = row["AssetType"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("invalid asset type")?;
        if uic != 42 || asset != "FxSpot" {
            return Ok(false);
        }
        self.matches(row)?;
        Ok(true)
    }
}

async fn flat(reader: &mut SimReader, account: &Account<'_>) -> anyhow::Result<Value> {
    let mut orders = 0;
    for row in pages(reader, "/port/v1/orders/me", "").await? {
        if account.target(&row)? {
            orders += 1;
        }
    }
    let mut net = 0_i64;
    let mut positions = Vec::new();
    for row in pages(reader, "/port/v1/positions/me", "").await? {
        let base = &row["PositionBase"];
        if account.target(base)? {
            account.matches(&row)?;
            let amount = quantity(&base["Amount"])?;
            ensure!(
                base.get("Status").is_none_or(|s| s == "Open")
                    && base
                        .get("RelatedOpenOrders")
                        .is_none_or(|v| v.as_array().is_some_and(Vec::is_empty)),
                "unconfirmed position or related orders"
            );
            ensure!(
                base["IsForceOpen"] == false,
                "force-open position requires human review"
            );
            net = net.checked_add(amount).context("net position overflow")?;
            positions.push(amount);
        }
    }
    ensure!(
        orders == 0 && net == 0,
        "open_orders={orders} position_net={net}"
    );
    Ok(json!({"open_orders":orders, "position_net":net, "position_amounts":positions}))
}

#[derive(Clone)]
pub(super) struct Fill {
    pub time: OffsetDateTime,
    pub units: i64,
    pub price: Milli,
    pub side: Side,
    pub id: String,
}

pub(super) struct Order {
    pub reference: String,
    pub side: Side,
    pub requested: i64,
    pub first: OffsetDateTime,
    pub fills: Vec<Fill>,
    pub status: String,
}

pub(super) struct Evidence {
    pub from: OffsetDateTime,
    pub until: OffsetDateTime,
    pub orders: BTreeMap<String, Order>,
    pub absent: BTreeSet<String>,
    pub bytes: Vec<u8>,
}

fn missing(rows: &[Row], orders: &BTreeMap<String, Order>) -> BTreeSet<String> {
    unresolved(rows)
        .filter(|d| !orders.values().any(|order| order.reference == d.idem_key))
        .map(|d| d.idem_key.clone())
        .collect()
}

// Last is deliberately independent of the time filter. Its rows need not
// include prior partial executions, so never use them for fill accounting.
async fn confirm_absence(
    reader: &mut SimReader,
    account: &Account<'_>,
    absent: &BTreeSet<String>,
    orders: &BTreeMap<String, Order>,
    from: OffsetDateTime,
    until: OffsetDateTime,
) -> anyhow::Result<usize> {
    if absent.is_empty() {
        return Ok(0);
    }
    let last = pages(reader, HISTORY, "?EntryType=Last").await?;
    for row in &last {
        let reference = match row.get("ExternalReference") {
            None => "",
            Some(value) => value.as_str().context("invalid unfiltered reference")?,
        };
        ensure!(
            !absent.contains(reference),
            "missing reference found in unfiltered broker history"
        );
        if !account.target(row)? {
            continue;
        }
        let id = row["OrderId"]
            .as_str()
            .filter(|s| digits(s))
            .context("invalid unfiltered order id")?;
        let at = parse_time(
            row["ActivityTime"]
                .as_str()
                .context("missing unfiltered activity time")?,
        )?;
        ensure!(
            row["SubStatus"] == "Confirmed"
                && matches!(
                    row["Status"].as_str(),
                    Some("FinalFill" | "Cancelled" | "Expired" | "DoneForDay" | "Rejected")
                ),
            "unconfirmed unfiltered order"
        );
        if (from..=until).contains(&at) {
            ensure!(
                orders
                    .get(id)
                    .is_some_and(|o| o.reference == reference && row["Status"] == o.status),
                "unfiltered history contradicts time-filtered history"
            );
        }
    }
    Ok(last.len())
}

pub(super) async fn collect(
    mut reader: SimReader,
    key: &str,
    rows: &[Row],
    from: OffsetDateTime,
    clock: fn() -> OffsetDateTime,
) -> anyhow::Result<Evidence> {
    let accounts = pages(&mut reader, "/port/v1/accounts/me", "").await?;
    let [only] = accounts.as_slice() else {
        bail!("cannot attribute history across multiple accounts")
    };
    saxo::account::check_account(
        &json!({"Data":accounts}).to_string(),
        key,
        saxo::env::Env::Sim,
    )
    .map_err(|_| anyhow::anyhow!("SIM account mismatch"))?;
    let account = Account {
        key,
        id: only["AccountId"].as_str(),
    };
    let first = flat(&mut reader, &account).await?;
    let earliest = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    let until = clock();
    ensure!(from <= until, "journal is in the future");
    let query = format!(
        "?EntryType=All&FromDateTime={}&ToDateTime={}",
        from.format(&Rfc3339)?.replace(':', "%3A"),
        until.format(&Rfc3339)?.replace(':', "%3A")
    );
    let data = pages(&mut reader, HISTORY, &query).await?;
    let (orders, audit) = history(data, &account, rows, from, until)?;
    let absent = missing(rows, &orders);
    let last_count = confirm_absence(&mut reader, &account, &absent, &orders, from, until).await?;
    tokio::time::sleep_until(earliest).await;
    let second = flat(&mut reader, &account).await?;
    let bytes = serde_json::to_vec(&json!({
        "instrument":"USD/JPY.SAXO", "from":from.format(&Rfc3339)?, "until":until.format(&Rfc3339)?,
        "snapshots":[first,second], "activities":audit,
        "unfiltered_last_count": (!absent.is_empty()).then_some(last_count),
        "absent_references":absent
    }))?;
    Ok(Evidence {
        absent,
        from,
        until,
        orders,
        bytes,
    })
}

fn history(
    data: Vec<Value>,
    account: &Account<'_>,
    rows: &[Row],
    from: OffsetDateTime,
    until: OffsetDateTime,
) -> anyhow::Result<(BTreeMap<String, Order>, Vec<Value>)> {
    let mut sorted = Vec::new();
    for row in data {
        if !account.target(&row)? {
            ensure!(
                !rows.iter().any(|r| row["ExternalReference"] == r.idem_key),
                "reference belongs to another instrument"
            );
            continue;
        }
        let at = parse_time(
            row["ActivityTime"]
                .as_str()
                .context("missing activity time")?,
        )?;
        ensure!(
            (from..=until).contains(&at),
            "activity outside requested interval"
        );
        let log = row["LogId"]
            .as_str()
            .filter(|v| digits(v) && Some(*v) != account.id && *v != account.key)
            .context("invalid log id")?
            .parse::<u128>()?;
        sorted.push((at, log, row));
    }
    sorted.sort_by_key(|(at, log, _)| (*at, *log));
    let mut orders = BTreeMap::new();
    let mut audit = Vec::new();
    let mut seen = HashSet::new();
    let mut totals = BTreeMap::new();
    for (at, log, row) in sorted {
        let id = row["OrderId"]
            .as_str()
            .filter(|s| digits(s) && Some(*s) != account.id && *s != account.key)
            .context("invalid order id")?;
        let reference = match row.get("ExternalReference") {
            None => "",
            Some(v) => v.as_str().context("invalid external reference")?,
        };
        let status = row["Status"].as_str().context("missing activity status")?;
        let requested = quantity(&row["Amount"])?;
        let side = match row["BuySell"].as_str() {
            Some("Buy") => Side::Buy,
            Some("Sell") => Side::Sell,
            _ => bail!("invalid activity side"),
        };
        let order = orders.entry(id.to_owned()).or_insert_with(|| Order {
            reference: reference.to_owned(),
            side,
            requested,
            first: at,
            fills: Vec::new(),
            status: String::new(),
        });
        ensure!(
            requested > 0
                && order.requested == requested
                && order.side == side
                && order.reference == reference,
            "inconsistent order identity"
        );
        ensure!(
            !matches!(
                order.status.as_str(),
                "FinalFill" | "Cancelled" | "Expired" | "DoneForDay" | "Rejected"
            ),
            "activity after terminal outcome"
        );
        let total = totals.entry(id.to_owned()).or_insert(0_i64);
        // Requested messages are normal before confirmation (including a
        // cancel racing a fill). They cannot by themselves resolve anything.
        if row["SubStatus"] == "Requested" && matches!(status, "Placed" | "Changed" | "Cancelled") {
            ensure!(
                row.get("FillAmount").is_none()
                    && row.get("ExecutionPrice").is_none()
                    && row
                        .get("FilledAmount")
                        .map(quantity)
                        .transpose()?
                        .is_none_or(|v| v == *total),
                "unconfirmed execution"
            );
            continue;
        }
        ensure!(
            row["SubStatus"] == "Confirmed" && seen.insert(log),
            "unconfirmed or duplicate activity"
        );
        let mut execution = None;
        let mut amount = None;
        if matches!(status, "FinalFill" | "Fill" | "PartialFill") {
            let units = quantity(&row["FillAmount"])?;
            let cumulative = quantity(&row["FilledAmount"])?;
            ensure!(
                units > 0
                    && total.checked_add(units) == Some(cumulative)
                    && cumulative <= requested
                    && (status == "FinalFill") == (cumulative == requested),
                "incomplete or inconsistent fills"
            );
            *total = cumulative;
            let price = serde_json::from_value::<Milli>(row["ExecutionPrice"].clone())
                .context("invalid execution price")?;
            ensure!(price.0 > 0, "invalid execution price");
            execution = Some(price);
            amount = Some(units);
            order.fills.push(Fill {
                time: at,
                units,
                price,
                side,
                id: id.to_owned(),
            });
        } else {
            ensure!(
                matches!(
                    status,
                    "Placed" | "Changed" | "Cancelled" | "Expired" | "DoneForDay" | "Rejected"
                ),
                "unknown activity status"
            );
            ensure!(
                row.get("FillAmount").is_none()
                    && row.get("ExecutionPrice").is_none()
                    && row
                        .get("FilledAmount")
                        .map(quantity)
                        .transpose()?
                        .is_none_or(|v| v == *total),
                "unexplained execution"
            );
        }
        order.status = status.to_owned();
        // Construct evidence from validated fields only. Never serialize the
        // response object, a foreign reference, free text, or a paging URL.
        let own = rows
            .iter()
            .find(|r| r.idem_key == reference)
            .map(|r| &r.idem_key);
        audit.push(json!({"OrderId":id,"LogId":log.to_string(),"ActivityTime":at.format(&Rfc3339)?,
            "Status":status,"SubStatus":"Confirmed","BuySell":side,"Amount":requested,
            "ExternalReference":own,"FilledAmount":*total,"FillAmount":amount,"ExecutionPrice":execution}));
    }
    ensure!(
        orders.values().all(|o| matches!(
            o.status.as_str(),
            "FinalFill" | "Cancelled" | "Expired" | "DoneForDay" | "Rejected"
        )),
        "order outcome unconfirmed"
    );
    Ok((orders, audit))
}

#[cfg(test)]
pub(super) fn synthetic(
    work: &Work<'_>,
    data: Vec<Value>,
    until: OffsetDateTime,
) -> anyhow::Result<Evidence> {
    let (orders, audit) = history(
        data,
        &Account {
            key: "synthetic-account",
            id: Some("synthetic-id"),
        },
        &work.rows,
        work.from,
        until,
    )?;
    Ok(Evidence {
        // Synthetic history models an empty independent Last response.
        absent: missing(&work.rows, &orders),
        orders,
        from: work.from,
        until,
        bytes: serde_json::to_vec(&audit)?,
    })
}
