//! `pkdump-ship` — the ownership outbox into the tenant zone (`pd-dxn3`).
//!
//! An **offline** job, like `pkdump-lake-derive` and the transform tier
//! beside it. Nothing that serves a request runs this, and nothing that
//! serves a request holds the credentials it needs: the tenant zone's profile
//! reaches `tenant/` and the master key derives everybody's key, and an
//! always-on web server holding either would be the coupling the whole zone
//! split exists to prevent.
//!
//! ```text
//! pkdump-ship run                      # every registered tenant
//! pkdump-ship run --tenant alice       # one, by handle or by database id
//! pkdump-ship status                   # what is pending, and any gaps
//! pkdump-ship decrypt --key tenant/…   # read one part back
//! pkdump-ship holdings                 # the zone back into `zone_holdings`
//! ```
//!
//! Exit status is the run's, and there are four of them — see
//! [`pkdump_ship::run`]. `deploy/ship.sh` is what turns them into a journal
//! line and, for two of them, an alarm.

use std::io::Write;
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};
use pkdump_ship::run::{DEFAULT_MAX_ROWS, Outcome};

#[derive(Parser)]
#[command(
    name = "pkdump-ship",
    about = "Ship the ownership outbox into the tenant zone",
    long_about = None,
    version
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Ship every registered tenant's outbox.
    Run(RunArgs),
    /// Report what is unshipped, and every gap ever recorded.
    Status(ScopeArgs),
    /// Read one shipped part back, decrypting it under its tenant's key.
    Decrypt(DecryptArgs),
    /// Materialise the zone's holdings into each tenant's `zone_holdings`.
    ///
    /// Phase 3's first half (`pd-szh2`): what the lake transform values a
    /// collection FROM when it is told to read the zone rather than
    /// `collection`. Reads the zone, writes one staging table per tenant, and
    /// touches nothing else.
    Holdings(ScopeArgs),
}

#[derive(Args)]
struct ScopeArgs {
    /// The PokeDumpster data directory. Defaults to `$PKDUMP_HOME`.
    #[arg(long, value_name = "DIR")]
    data_dir: Option<PathBuf>,

    /// One tenant, by handle or by database id. Defaults to all of them.
    #[arg(long, value_name = "TENANT")]
    tenant: Option<String>,
}

#[derive(Args)]
struct RunArgs {
    #[command(flatten)]
    scope: ScopeArgs,

    /// Outbox rows per part.
    ///
    /// This is part of how an object is ADDRESSED, not a tuning knob: a part
    /// is named for the sequence range it carries, so changing this changes
    /// which ranges exist. Re-shipping an already-shipped stretch under a
    /// different value writes new objects holding the same events rather than
    /// landing on the old ones. Harmless — a reader keys on `seq` — but not
    /// free, so it is spelled out rather than fiddled with.
    #[arg(long, value_name = "N", default_value_t = DEFAULT_MAX_ROWS)]
    max_rows: usize,

    /// Skip the nightly refresh of holdings nearing the zone's expiry (sp-jsouzc).
    ///
    /// For the container gates only: their fixtures back-date outbox events by
    /// months, which the refresh would read as holdings about to expire and
    /// re-emit, changing the object counts those gates exist to assert. The
    /// shipped unit never passes it.
    #[arg(long)]
    no_refresh: bool,
}

#[derive(Args)]
struct DecryptArgs {
    /// The object key, exactly as it is in the zone. The `database_id=`
    /// component is what says whose key to derive — there is no flag for it,
    /// because a part that decrypted under an id other than the one in its
    /// own path would be a part in the wrong tenant's partition.
    #[arg(long, value_name = "KEY")]
    key: String,

    /// Write the decrypted Parquet here instead of summarising it.
    #[arg(short, long, value_name = "FILE")]
    out: Option<PathBuf>,

    /// Print the events as JSON lines.
    #[arg(long)]
    json: bool,

    /// The PokeDumpster data directory. Defaults to `$PKDUMP_HOME`.
    #[arg(long, value_name = "DIR")]
    data_dir: Option<PathBuf>,
}

fn main() {
    let cli = Cli::parse();
    let code = match run(cli) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("pkdump-ship: {e:#}");
            1
        }
    };
    std::process::exit(code);
}

fn run(cli: Cli) -> anyhow::Result<i32> {
    match cli.command {
        Command::Run(a) => {
            adopt_data_dir(a.scope.data_dir.as_deref());
            do_run(&a)
        }
        Command::Status(a) => {
            adopt_data_dir(a.data_dir.as_deref());
            do_status(&a)
        }
        Command::Decrypt(a) => {
            adopt_data_dir(a.data_dir.as_deref());
            do_decrypt(&a)
        }
        Command::Holdings(a) => {
            adopt_data_dir(a.data_dir.as_deref());
            do_holdings(&a)
        }
    }
}

/// `--data-dir` is `$PKDUMP_HOME` said on the command line, which is what
/// every containerised job here does (`--data-dir /data`).
fn adopt_data_dir(dir: Option<&std::path::Path>) {
    if let Some(dir) = dir {
        // SAFETY: argument parsing, before any thread exists.
        unsafe { std::env::set_var("PKDUMP_HOME", dir) };
    }
}

fn tenants_in_scope(scope: &ScopeArgs) -> anyhow::Result<Vec<pkdump_db::tenants::Tenant>> {
    let all = pkdump_db::tenants::list()?;
    let Some(wanted) = &scope.tenant else {
        return Ok(all);
    };
    let found: Vec<_> = all
        .into_iter()
        .filter(|t| &t.user.handle == wanted || &t.user.database_id == wanted)
        .collect();
    if found.is_empty() {
        anyhow::bail!(
            "no registered tenant is called {wanted:?}. `pkdump tenant list` says who there is; \
             a tenant that is not in the registry has no database_id, and the tenant zone is \
             partitioned by database_id."
        );
    }
    Ok(found)
}

fn do_run(a: &RunArgs) -> anyhow::Result<i32> {
    anyhow::ensure!(a.max_rows > 0, "--max-rows must be at least 1");

    let tenants = tenants_in_scope(&a.scope)?;
    if tenants.is_empty() {
        // Not a failure: a box with no tenants has nothing to ship and
        // nothing is wrong with it. It is said out loud because a registry
        // that came back empty from a restore looks exactly like this.
        println!("No registered tenants. Nothing to ship.");
        return Ok(0);
    }

    let (zone, config) = dumpster_kit_lake::open_tenant_zone(&pkdump_site::lake_env())?;
    let registry = pkdump_db::registry::open()?;

    println!(
        "==> shipping {} tenant(s) to {} as {}",
        tenants.len(),
        zone.describe(),
        config.profile
    );
    let _ = std::io::stdout().flush();

    // Holdings nearing the zone's expiry go back into the outbox first, so they ship tonight.
    let mut refresh_failed = false;
    let refreshed = if a.no_refresh {
        vec![]
    } else {
        pkdump_ship::refresh_all(&tenants, chrono::Utc::now())
    };
    for r in refreshed {
        match r.events {
            Ok(n) => println!(
                "    refresh {} ({}): {n} holding(s) re-emitted (older than {} days)",
                r.handle,
                r.database_id,
                pkdump_ship::REFRESH_AGE_DAYS
            ),
            // Not fatal: the shipment still runs, and a holding has 30 more nights.
            Err(why) => {
                refresh_failed = true;
                eprintln!(
                    "    refresh {} ({}): FAILED — {why}",
                    r.handle, r.database_id
                );
            }
        }
    }
    let _ = std::io::stdout().flush();

    let report = pkdump_ship::ship_all(zone.as_ref(), &config, &registry, &tenants, a.max_rows);
    let outcome = report.outcome();

    println!();
    match outcome {
        Outcome::Clean => println!(
            "OK — {} event(s) in {} part(s) across {} tenant(s)",
            report.events(),
            report.parts(),
            report.tenants.len()
        ),
        Outcome::Partial => {
            eprintln!(
                "PARTIAL — {} of {} tenant(s) skipped; the rest shipped {} event(s)",
                report.skipped().len(),
                report.tenants.len(),
                report.events()
            );
        }
        Outcome::Gap => {
            eprintln!(
                "SEQUENCE GAP — {} range(s) of the outbox were LOST and are recorded in each \
                 collection's ownership_outbox_gap. The tenant zone is INCOMPLETE for:",
                report.gaps().len()
            );
            for (database_id, gap) in report.gaps() {
                eprintln!("  {database_id}: {gap} ({} event(s))", gap.events());
            }
            eprintln!(
                "The rows that were still there have been shipped — the loss already happened, \
                 and withholding what remains would only add to it."
            );
        }
        Outcome::Failed => {
            eprintln!(
                "FAILED — nothing shipped. Every one of the {} registered tenant(s) was skipped, \
                 which is a fault of the run rather than of any tenant:",
                report.tenants.len()
            );
            for (database_id, why) in report.skipped() {
                eprintln!("  {database_id}: {why}");
            }
        }
    }
    // A refresh that failed is a partial night even when every shipment was clean: the
    // holdings it was to save are still in the zone, but with fewer nights to spare.
    if refresh_failed && outcome == Outcome::Clean {
        eprintln!("PARTIAL — the refresh failed for some tenant(s); see the lines above");
        return Ok(Outcome::Partial.code());
    }
    Ok(outcome.code())
}

fn do_status(a: &ScopeArgs) -> anyhow::Result<i32> {
    let tenants = tenants_in_scope(a)?;
    if tenants.is_empty() {
        println!("No registered tenants.");
        return Ok(0);
    }
    println!(
        "{:<28} {:<14} {:>10} {:>8}  GAPS",
        "DATABASE ID", "HANDLE", "SHIPPED", "PENDING"
    );
    let mut any_gap = false;
    for tenant in &tenants {
        if !tenant.path.exists() {
            println!(
                "{:<28} {:<14} {:>10} {:>8}  (no database on this box)",
                tenant.user.database_id, tenant.user.handle, "-", "-"
            );
            continue;
        }
        let conn = pkdump_db::open_user(&tenant.path)?;
        let gaps = pkdump_ship::cursor::gaps(&conn)?;
        any_gap |= !gaps.is_empty();
        println!(
            "{:<28} {:<14} {:>10} {:>8}  {}",
            tenant.user.database_id,
            tenant.user.handle,
            pkdump_ship::cursor::shipped_thru(&conn)?,
            pkdump_ship::cursor::pending(&conn)?,
            if gaps.is_empty() {
                "-".to_string()
            } else {
                gaps.iter()
                    .map(|g| format!("{}..{}", g.from_seq, g.to_seq))
                    .collect::<Vec<_>>()
                    .join(",")
            }
        );
    }
    if any_gap {
        println!();
        println!(
            "A gap is a stretch of outbox events that was LOST before it reached the zone. It \
             stays in the ledger until an operator clears it — the shipper never does, because \
             the shipper is not what reconciles it."
        );
    }
    Ok(0)
}

/// The zone, back into every tenant's `zone_holdings`.
///
/// Exit status is [`Outcome`]'s, minus the gap — a reader cannot detect one,
/// and pretending otherwise would give the wrapper a status the run cannot
/// substantiate. Gaps are the shipper's to find, and it has already recorded
/// them in the collection this run is writing into.
///
/// A tenant that has shipped nothing materialises **an empty table**, not
/// nothing at all. The difference matters: an absent table makes the
/// transform refuse and say so, where a stale one from last week would value
/// today's collection at last week's holdings and look entirely correct.
fn do_holdings(a: &ScopeArgs) -> anyhow::Result<i32> {
    let tenants = tenants_in_scope(a)?;
    if tenants.is_empty() {
        println!("No registered tenants. Nothing to read.");
        return Ok(0);
    }

    let (source, config) = dumpster_kit_lake::open_tenant_zone_reader(&pkdump_site::lake_env())?;
    let registry = pkdump_db::registry::open()?;
    let read_at = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();

    println!(
        "==> reading {} tenant(s) from {} as {}",
        tenants.len(),
        source.describe(),
        config.profile
    );
    let _ = std::io::stdout().flush();

    let mut skipped = Vec::new();
    for tenant in &tenants {
        let id = &tenant.user.database_id;
        match materialize_one(source.as_ref(), &config, &registry, tenant, &read_at) {
            Ok(Some(holdings)) => println!(
                "    {} ({}): {} card(s) + {} sealed lot(s) from {} part(s) over {} \
                 partition(s), through seq {}",
                tenant.user.handle,
                id,
                holdings.count_of("collection"),
                holdings.count_of("sealed_collection"),
                holdings.parts,
                holdings.partitions.len(),
                holdings.max_seq
            ),
            // Revoked. The key refuses to derive and that refusal is the
            // authority; there is nothing of theirs to read, by design.
            Ok(None) => println!(
                "    {} ({}): revoked — not read, by design",
                tenant.user.handle, id
            ),
            Err(e) => {
                let why = e.to_string();
                println!(
                    "    skipped {id}: {}",
                    why.lines().next().unwrap_or(why.as_str())
                );
                skipped.push((id.clone(), why));
            }
        }
        let _ = std::io::stdout().flush();
    }

    println!();
    if skipped.is_empty() {
        println!(
            "OK — {} tenant(s) materialised from the zone",
            tenants.len()
        );
        return Ok(Outcome::Clean.code());
    }
    let outcome = if skipped.len() == tenants.len() {
        eprintln!(
            "FAILED — nothing materialised. Every one of the {} registered tenant(s) was \
             skipped, which is a fault of the run rather than of any tenant:",
            tenants.len()
        );
        Outcome::Failed
    } else {
        eprintln!(
            "PARTIAL — {} of {} tenant(s) skipped:",
            skipped.len(),
            tenants.len()
        );
        Outcome::Partial
    };
    for (id, why) in &skipped {
        eprintln!("  {id}: {why}");
    }
    Ok(outcome.code())
}

/// One tenant. `Ok(None)` is a deliberate revocation, which is not a failure.
fn materialize_one(
    source: &dyn dumpster_kit_lake::ObjectSource,
    config: &dumpster_kit_lake::TenantZoneConfig,
    registry: &rusqlite::Connection,
    tenant: &pkdump_db::tenants::Tenant,
    read_at: &str,
) -> anyhow::Result<Option<pkdump_ship::ZoneHoldings>> {
    let id = &tenant.user.database_id;
    // The key first, before the database is opened — the same order the
    // shipper uses, and for the same reason: a tenant whose holdings we have
    // undertaken not to hold is not one to go looking for.
    let key = match pkdump_ship::tenant_key(registry, id) {
        Ok(key) => key,
        Err(e) if e.is_deliberate_revocation() => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    anyhow::ensure!(
        tenant.path.exists(),
        "no database at {} for {id}",
        tenant.path.display()
    );

    let holdings = pkdump_ship::read(source, config, &key, id)?;
    // Named, not merely counted (pd-bbv7). A source the zone carries and this
    // reader has no staging table for is a holding nothing values, every
    // night, and the operator has to be able to read WHICH from one line.
    for (table, count) in &holdings.declined {
        eprintln!(
            "    {id}: {count} event(s) from `{table}` were not materialised — this reader \
             has no staging table for it, so nothing values those holdings"
        );
    }
    let conn = pkdump_db::open_user(&tenant.path)?;
    pkdump_ship::materialize(&conn, &holdings, read_at)?;
    Ok(Some(holdings))
}

fn do_decrypt(a: &DecryptArgs) -> anyhow::Result<i32> {
    let database_id = database_id_of(&a.key)?;
    let registry = pkdump_db::registry::open()?;
    let key = pkdump_ship::tenant_key(&registry, &database_id)?;

    let (source, config) = dumpster_kit_lake::open_tenant_zone_reader(&pkdump_site::lake_env())?;
    let object_key = config.rooted(a.key.clone());
    let sealed = source.get(&object_key)?;
    let parquet = pkdump_ship::cipher::open(&key, &object_key, &sealed)?;

    if let Some(path) = &a.out {
        std::fs::write(path, &parquet)?;
        println!(
            "{} bytes of Parquet written to {}",
            parquet.len(),
            path.display()
        );
        return Ok(0);
    }

    let events = pkdump_ship::encode::decode(parquet)?;
    if a.json {
        let mut out = std::io::stdout().lock();
        for e in &events {
            writeln!(
                out,
                "{}",
                serde_json::json!({
                    "seq": e.seq,
                    "occurred_at": e.occurred_at,
                    "source_table": e.source_table,
                    "op": e.op,
                    "row_id": e.row_id,
                    "payload": serde_json::from_str::<serde_json::Value>(&e.payload)
                        .unwrap_or(serde_json::Value::String(e.payload.clone())),
                    // Every field the part carries, including provenance:
                    // "did last night's redrive actually reach the zone" is
                    // a question this view exists to answer.
                    "source": e.source,
                })
            )?;
        }
        return Ok(0);
    }

    match (events.first(), events.last()) {
        (Some(first), Some(last)) => println!(
            "{} event(s), seq {}..{}, {} .. {}",
            events.len(),
            first.seq,
            last.seq,
            first.occurred_at,
            last.occurred_at
        ),
        _ => println!("0 events"),
    }
    Ok(0)
}

/// The `database_id=` component of a tenant-zone key.
fn database_id_of(key: &str) -> anyhow::Result<String> {
    key.split('/')
        .find_map(|c| c.strip_prefix("database_id="))
        .map(str::to_string)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "{key:?} has no database_id= component, so there is no way to know whose key \
                 would decrypt it. Every object in the tenant zone is partitioned by \
                 database_id first — see dumpster_kit_lake::tenant."
            )
        })
}
