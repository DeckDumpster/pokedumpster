//! PokeDumpster's shipper: `dumpster-kit-ship`, bound to this site.
//!
//! The shipper itself — the part layout, the sealed envelope, the cursor and gap ledger, the
//! zone read-back — is the kit's, once. What is PokeDumpster's is the four things the kit
//! cannot know: which tables are holdings ([`HOLDINGS_SOURCES`], with the triggers on them in
//! `pkdump-db`), how a tenant database is opened (`pkdump_db::open_user`, whose schema gate
//! must apply here too), where the registry lives, and the names its configuration derives
//! from ([`pkdump_site`]).
//!
//! Nothing here re-implements a step. Every item is a binding: a table name, a conversion
//! between this site's registry row and the kit's, or a kit call with this site's arguments
//! filled in.
//!
//! The operator binary is `pkdump-ship` (`src/bin/pkdump-ship.rs`) and `deploy/ship.sh` is
//! what turns its four exit statuses into a journal line and a page.

use std::path::Path;

use dumpster_kit_keys::TenantKey;
use dumpster_kit_lake::{ObjectSource, ObjectStore, TenantZoneConfig};
use dumpster_kit_ship::run::ShipContext;
use rusqlite::Connection;

pub use dumpster_kit_ship::{
    Event, Gap, Outcome, Part, Report, ShipError, Status, TenantOutcome, ZoneHoldings, cipher,
    cursor, encode, outbox, plan, run, zone,
};

/// The staging table Phase 3 reads for loose cards. Created by [`materialize`] from
/// `collection`, and named here because two implementations spell it — the shipper's read-back
/// and the transform's SQL.
pub const HOLDINGS_TABLE: &str = "zone_holdings";

/// The same for sealed product, derived from `sealed_collection` (`pd-bbv7`).
pub const SEALED_HOLDINGS_TABLE: &str = "zone_sealed_holdings";

/// Where the rows in [`HOLDINGS_TABLE`] came from: which parts, how far through the outbox,
/// and when.
pub const HOLDINGS_RUN_TABLE: &str = dumpster_kit_ship::zone::HOLDINGS_RUN_TABLE;

/// The outbox source tables whose events become holdings, each with the staging table its
/// reduction lands in.
///
/// This is the reader's whole notion of what the zone carries, and it is held to
/// `pkdump_db::outbox::SOURCE_TABLES` by `every_outbox_source_has_a_staging_table`: a source
/// the outbox ships and this reader has no table for would be declined every night, silently
/// and forever, which is exactly how sealed stayed out of every valuation.
pub const HOLDINGS_SOURCES: &[(&str, &str)] = &[
    ("collection", HOLDINGS_TABLE),
    ("sealed_collection", SEALED_HOLDINGS_TABLE),
];

/// The kit's view of one of this site's tenants.
pub fn tenant(t: &pkdump_db::tenants::Tenant) -> dumpster_kit_ship::Tenant {
    dumpster_kit_ship::Tenant {
        user: kit_user(&t.user),
        path: t.path.clone(),
    }
}

/// This site's registry row as the kit's.
///
/// The two registries are one table with one schema (`schema_registry.sql`); only the Rust
/// type differs until the tenancy cutover makes them the same one.
pub fn kit_user(u: &pkdump_db::registry::User) -> dumpster_kit_tenancy::registry::User {
    dumpster_kit_tenancy::registry::User {
        database_id: u.database_id.clone(),
        handle: u.handle.clone(),
        created_at: u.created_at.clone(),
        state: match u.state {
            pkdump_db::registry::UserState::Active => {
                dumpster_kit_tenancy::registry::UserState::Active
            }
            pkdump_db::registry::UserState::Detached => {
                dumpster_kit_tenancy::registry::UserState::Detached
            }
        },
        retired_at: u.retired_at.clone(),
    }
}

/// Everything one shipping run needs that is not a tenant, with this site's answers.
pub fn with_context<T>(
    zone: &dyn ObjectStore,
    config: &TenantZoneConfig,
    registry: &Connection,
    f: impl FnOnce(&ShipContext<'_>) -> T,
) -> T {
    let keys = pkdump_site::key_env();
    let (crash_var, cli) = ShipContext::names(&pkdump_site::app());
    let open_tenant = |path: &Path| -> dumpster_kit_ship::Result<Connection> {
        pkdump_db::open_user(path).map_err(|e| ShipError::Tenancy(tenancy_error(e)))
    };
    f(&ShipContext {
        keys: &keys,
        zone,
        config,
        registry,
        open_tenant: &open_tenant,
        crash_var,
        cli,
    })
}

/// A `pkdump-db` failure as the kernel's, for the kit's `open_tenant` seam. A schema-version
/// refusal stays a schema-version refusal — it is the one error there that is never retryable.
fn tenancy_error(e: pkdump_db::DbError) -> dumpster_kit_tenancy::TenancyError {
    use dumpster_kit_tenancy::TenancyError;
    match e {
        pkdump_db::DbError::SchemaVersion(m) => TenancyError::SchemaVersion(m),
        pkdump_db::DbError::Sqlite(e) => TenancyError::Sqlite(e),
        other => TenancyError::Env(other.to_string()),
    }
}

/// Ship every tenant in `tenants`, one at a time. See [`dumpster_kit_ship::ship_all`].
pub fn ship_all(
    zone: &dyn ObjectStore,
    config: &TenantZoneConfig,
    registry: &Connection,
    tenants: &[pkdump_db::tenants::Tenant],
    max_rows: usize,
) -> Report {
    let kit: Vec<_> = tenants.iter().map(tenant).collect();
    with_context(zone, config, registry, |ctx| {
        dumpster_kit_ship::ship_all(ctx, &kit, max_rows)
    })
}

/// Ship one tenant. See [`dumpster_kit_ship::ship_one`].
pub fn ship_one(
    zone: &dyn ObjectStore,
    config: &TenantZoneConfig,
    registry: &Connection,
    tenant_: &pkdump_db::tenants::Tenant,
    max_rows: usize,
) -> TenantOutcome {
    with_context(zone, config, registry, |ctx| {
        dumpster_kit_ship::ship_one(ctx, &tenant(tenant_), max_rows)
    })
}

/// Read a tenant's holdings back out of the zone, for this site's sources.
pub fn read(
    source: &dyn ObjectSource,
    config: &TenantZoneConfig,
    key: &TenantKey,
    database_id: &str,
) -> dumpster_kit_ship::Result<ZoneHoldings> {
    dumpster_kit_ship::zone::read(source, config, key, database_id, HOLDINGS_SOURCES)
}

/// Stage what [`read`] found into this site's staging tables.
pub fn materialize(
    conn: &Connection,
    holdings: &ZoneHoldings,
    read_at: &str,
) -> dumpster_kit_ship::Result<usize> {
    dumpster_kit_ship::zone::materialize(conn, holdings, HOLDINGS_SOURCES, read_at)
}

/// The per-tenant key for `database_id`, under this site's key custody.
pub fn tenant_key(
    registry: &Connection,
    database_id: &str,
) -> dumpster_kit_keys::Result<TenantKey> {
    dumpster_kit_keys::tenant_key(&pkdump_site::key_env(), registry, database_id)
}

/// Nights of margin a holding keeps before the zone's expiry could take it: a refresh that
/// fails for a month still leaves the zone whole.
pub const REFRESH_MARGIN_DAYS: u32 = 30;

/// A holding whose newest event in the zone is older than this is re-emitted. Derived from the
/// zone's own retention, never spelled as a second number (sp-jsouzc).
pub const REFRESH_AGE_DAYS: u32 = dumpster_kit_lake::tenant::RETENTION_DAYS - REFRESH_MARGIN_DAYS;

/// What the refresh did for one tenant.
#[derive(Debug)]
pub struct Refreshed {
    pub database_id: String,
    pub handle: String,
    /// Holdings re-emitted into the outbox, or why the tenant could not be refreshed.
    pub events: Result<usize, String>,
}

/// Re-emit, for each tenant, every holding whose newest event is older than
/// [`REFRESH_AGE_DAYS`] as of `now`. The events are ordinary outbox rows, so the shipment that
/// follows carries them into the zone that same night.
///
/// A tenant with no database on this box is skipped silently here — the shipper names it.
pub fn refresh_all(
    tenants: &[pkdump_db::tenants::Tenant],
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<Refreshed> {
    const FORMAT: &str = "%Y-%m-%dT%H:%M:%S%.3fZ";
    let scope = pkdump_db::outbox::Scope::Stale {
        before: (now - chrono::Duration::days(REFRESH_AGE_DAYS.into()))
            .format(FORMAT)
            .to_string(),
        at: now.format(FORMAT).to_string(),
    };
    tenants
        .iter()
        .filter(|t| t.path.exists())
        .map(|t| Refreshed {
            database_id: t.user.database_id.clone(),
            handle: t.user.handle.clone(),
            events: (|| {
                let mut conn = pkdump_db::open_user(&t.path).map_err(|e| e.to_string())?;
                pkdump_db::outbox::emit(&mut conn, &scope, false)
                    .map(|e| e.events)
                    .map_err(|e| e.to_string())
            })(),
        })
        .collect()
}

/// The exit status of `pkdump-ship holdings` when a tenant was REFUSED because holdings staged
/// by the previous read are gone from the zone with no deletion event to account for them
/// (sp-t1npvi). `deploy/ship.sh` pages on it; a skip alone is exit 2 and does not page.
pub const EXIT_VANISHED: i32 = 4;

/// A tenant refused by the read-back: staged holdings vanished without a deletion.
#[derive(Debug)]
pub struct VanishedHoldings {
    pub handle: String,
    pub database_id: String,
    /// Source table -> how many of the previous read's rows are gone and unexplained.
    pub per_source: std::collections::BTreeMap<String, usize>,
}

impl std::fmt::Display for VanishedHoldings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let n = |t: &str| self.per_source.get(t).copied().unwrap_or(0);
        write!(
            f,
            "VANISHED {}: {} card(s) and {} sealed lot(s) staged by the previous read are gone \
             from the zone with no deletion event shipped since. Refused; the staged tables \
             are left as the previous read wrote them. If the zone lost parts, repair with: \
             pkdump outbox emit --all --tenant {}",
            self.database_id,
            n("collection"),
            n("sealed_collection"),
            self.handle
        )
    }
}

impl std::error::Error for VanishedHoldings {}

/// The exit status of a read-back over `tenants` tenants, `skipped` of which failed and
/// `vanished` of which were refused for vanished holdings. Vanished outranks the rest: it is
/// the one that must page, and the others are in the journal either way.
pub fn readback_exit_code(tenants: usize, skipped: usize, vanished: usize) -> i32 {
    if vanished > 0 {
        EXIT_VANISHED
    } else if skipped == 0 {
        Outcome::Clean.code()
    } else if skipped == tenants {
        Outcome::Failed.code()
    } else {
        Outcome::Partial.code()
    }
}

/// Which of the previous read's staged rows are missing from `holdings` and not explained by a
/// deletion event after that read. Empty on a first read.
fn vanished_rows(
    conn: &Connection,
    source: &dyn ObjectSource,
    config: &TenantZoneConfig,
    key: &TenantKey,
    database_id: &str,
    holdings: &ZoneHoldings,
) -> anyhow::Result<std::collections::BTreeMap<String, usize>> {
    use rusqlite::OptionalExtension;
    use std::collections::{BTreeMap, BTreeSet};
    let previous_max: Option<i64> = conn
        .query_row(
            &format!("SELECT max_seq FROM {HOLDINGS_RUN_TABLE} WHERE dataset = 'holdings'"),
            [],
            |r| r.get(0),
        )
        .optional()?;
    let Some(previous_max) = previous_max else {
        return Ok(BTreeMap::new());
    };

    let mut missing: BTreeSet<(String, i64)> = BTreeSet::new();
    for (table, staging) in HOLDINGS_SOURCES {
        let exists: bool = conn.query_row(
            "SELECT count(*) > 0 FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [staging],
            |r| r.get(0),
        )?;
        if !exists {
            continue;
        }
        let mut stmt = conn.prepare(&format!("SELECT id FROM {staging}"))?;
        for id in stmt.query_map([], |r| r.get::<_, i64>(0))? {
            let pair = ((*table).to_string(), id?);
            if !holdings.rows.contains_key(&pair) {
                missing.insert(pair);
            }
        }
    }
    if missing.is_empty() {
        return Ok(BTreeMap::new());
    }

    for pair in deleted_after(source, config, key, database_id, previous_max)? {
        missing.remove(&pair);
    }
    let mut per_source = BTreeMap::new();
    for (table, _) in missing {
        *per_source.entry(table).or_insert(0) += 1;
    }
    Ok(per_source)
}

/// The `(source_table, row_id)` pairs with a deletion event whose `seq` is after `after`.
/// Parts that end at or before `after` cannot carry one and are not opened.
fn deleted_after(
    source: &dyn ObjectSource,
    config: &TenantZoneConfig,
    key: &TenantKey,
    database_id: &str,
    after: i64,
) -> anyhow::Result<std::collections::BTreeSet<(String, i64)>> {
    let prefix = config.rooted(dumpster_kit_lake::dataset_prefix(
        database_id,
        dumpster_kit_lake::TenantDataset::Holdings,
    )?);
    let mut out = std::collections::BTreeSet::new();
    for object_key in source.list_keys(&prefix)? {
        if !object_key.ends_with(dumpster_kit_lake::PART_SUFFIX) {
            continue;
        }
        // `part-seq-<from>-<to>.parquet.enc`
        let ends_at = object_key
            .rsplit('/')
            .next()
            .and_then(|f| f.strip_prefix("part-seq-"))
            .and_then(|f| f.split('.').next())
            .and_then(|f| f.rsplit('-').next())
            .and_then(|to| to.parse::<i64>().ok());
        if ends_at.is_some_and(|to| to <= after) {
            continue;
        }
        let sealed = source.get(&object_key)?;
        let part = encode::decode(cipher::open(key, &object_key, &sealed)?)?;
        for e in part {
            if e.op == "delete" && e.seq > after {
                out.insert((e.source_table, e.row_id));
            }
        }
    }
    Ok(out)
}

/// One tenant's read-back: read the zone, refuse if staged holdings vanished without a
/// deletion, else stage. `Ok(None)` is a deliberate revocation, which is not a failure.
/// A refusal is a [`VanishedHoldings`] inside the error and writes nothing.
pub fn read_back_one(
    source: &dyn ObjectSource,
    config: &TenantZoneConfig,
    registry: &Connection,
    tenant: &pkdump_db::tenants::Tenant,
    read_at: &str,
) -> anyhow::Result<Option<ZoneHoldings>> {
    let id = &tenant.user.database_id;
    // The key first, before the database is opened — the same order the shipper uses, and for
    // the same reason: a tenant whose holdings we have undertaken not to hold is not one to go
    // looking for.
    let key = match tenant_key(registry, id) {
        Ok(key) => key,
        Err(e) if e.is_deliberate_revocation() => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    anyhow::ensure!(
        tenant.path.exists(),
        "no database at {} for {id}",
        tenant.path.display()
    );

    let holdings = read(source, config, &key, id)?;
    // Named, not merely counted (pd-bbv7): a source the zone carries and this reader has no
    // staging table for is a holding nothing values, every night.
    for (table, count) in &holdings.declined {
        eprintln!(
            "    {id}: {count} event(s) from `{table}` were not materialised — this reader \
             has no staging table for it, so nothing values those holdings"
        );
    }
    let conn = pkdump_db::open_user(&tenant.path)?;
    let per_source = vanished_rows(&conn, source, config, &key, id, &holdings)?;
    if !per_source.is_empty() {
        return Err(VanishedHoldings {
            handle: tenant.user.handle.clone(),
            database_id: id.clone(),
            per_source,
        }
        .into());
    }
    materialize(&conn, &holdings, read_at)?;
    Ok(Some(holdings))
}
