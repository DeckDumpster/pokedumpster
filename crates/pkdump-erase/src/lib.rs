//! PokeDumpster's deletion path: `dumpster-kit-erase`, bound to this site's key custody.
//!
//! Tombstone the tenant's key, drop their partition, and then prove the result by attempting
//! every read path and requiring each to fail — all of it the kit's, once. What is
//! PokeDumpster's is which master key the proof reads, and that is a name
//! ([`pkdump_site::key_env`]) rather than a behaviour, so these two functions only supply it.
//!
//! There is deliberately no timer: a deletion is an act somebody decides to perform on one
//! named account (`deploy/DELETION.md`).

use dumpster_kit_lake::{ObjectPurge, TenantZoneConfig};
use rusqlite::Connection;

pub use dumpster_kit_erase::{
    Check, Deletion, Dropped, EraseError, Proof, Result, StrayCopy, Sweep, Verdict, sweep,
};

/// The proof's types, at the path this crate has always spelled them.
pub mod verify {
    pub use dumpster_kit_erase::verify::*;
}

/// Delete `database_id` from the tenant zone and prove it. See [`dumpster_kit_erase::delete`].
pub fn delete(
    zone: &dyn ObjectPurge,
    config: &TenantZoneConfig,
    registry: &Connection,
    database_id: &str,
    reason: Option<&str>,
    stray: Option<&StrayCopy>,
) -> Result<Deletion> {
    dumpster_kit_erase::delete(
        &pkdump_site::key_env(),
        zone,
        config,
        registry,
        database_id,
        reason,
        stray,
    )
}

/// Attempt every read path to `database_id`'s holdings. See [`dumpster_kit_erase::verify()`].
pub fn verify(
    zone: &dyn ObjectPurge,
    config: &TenantZoneConfig,
    registry: &Connection,
    database_id: &str,
    stray: Option<&StrayCopy>,
) -> Result<Verdict> {
    dumpster_kit_erase::verify(
        &pkdump_site::key_env(),
        zone,
        config,
        registry,
        database_id,
        stray,
    )
}

/// Purge a detached tenant: remove its zone data and tombstone its key, PROVE both, and only
/// then remove its collection database and registry row (`pkdump tenant purge`, sp-yzwkhr).
///
/// The zone half goes first for the reason the deletion path puts the tombstone first: there is
/// no transaction across an object store and SQLite, and a purge interrupted after the database
/// is gone would leave a tenant's holdings in the zone with no registry row naming whose they
/// are. Zone first, a failure leaves the tenant exactly as detached as it was, and re-running
/// finishes the job. An unproven deletion stops the purge for the same reason.
///
/// A live tenant is refused before anything is touched: the tombstone is never lifted.
pub fn purge_tenant(
    zone: &dyn ObjectPurge,
    config: &TenantZoneConfig,
    database_id: &str,
) -> anyhow::Result<pkdump_db::registry::User> {
    use anyhow::bail;
    use pkdump_db::registry::UserState;

    let registry = pkdump_db::registry::open()?;
    let Some(user) = pkdump_db::registry::find(&registry, database_id)? else {
        bail!("no user with database id {database_id:?}");
    };
    if user.state == UserState::Active {
        bail!(
            "user {:?} is still active — `pkdump tenant detach {}` first",
            user.handle,
            user.handle
        );
    }

    let finish = format!(
        "finish it with `pkdump-erase delete --tenant {database_id} --yes`, then re-run \
         `pkdump tenant purge {database_id} --yes`"
    );
    let done = delete(
        zone,
        config,
        &registry,
        database_id,
        Some("tenant purged"),
        None,
    )
    .map_err(|e| {
        anyhow::anyhow!(
            "purge stopped at step 1 of 2, removing the tenant-zone data and tombstoning the key: \
             {e}. The collection database was NOT removed; {finish}"
        )
    })?;
    if !done.verdict.proven() {
        let failed: Vec<String> = done
            .verdict
            .failures()
            .iter()
            .map(|p| format!("{}: {}", p.check, p.detail))
            .collect();
        bail!(
            "purge stopped at step 1 of 2: the tenant-zone removal ran and is NOT PROVEN ({}). \
             The collection database was NOT removed; {finish}",
            failed.join("; ")
        );
    }
    Ok(pkdump_db::tenants::purge(database_id)?)
}
