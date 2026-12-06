//! `pkdump-db` — SQLite persistence for PokeDumpster.
//!
//! Owns the shared/user database split (PLAN.md §3.1): a read-only shared
//! catalog `ATTACH`ed to a mutable per-user collection database, plus the
//! application-layer foreign-key checks against the catalog. The full
//! schema for each database lives in `schema_shared.sql` / `schema_user.sql`
//! and is re-applied idempotently on every open (pokedumpster-luo).

pub mod batches;
pub mod binder;
pub mod binders;
pub mod bundles;
pub mod cards;
pub mod catalog;
pub mod catalog_prices;
pub mod clock;
pub mod collection;
pub mod collectr_export;
pub mod conditions;
pub mod deck_groups;
pub mod decks;
pub mod export;
pub mod import;
pub mod json_backup;
pub mod latest_prices;
pub mod manual_prices;
pub mod orders;
pub mod outbox;
pub mod prices;
pub mod raw_derivation;
pub mod registry;
pub mod schema_version;
pub mod sealed;
pub mod sealed_import;
pub mod search;
pub mod search_meta;
pub mod set_aliases;
pub mod sets;
pub mod sub_type_map;
pub mod tenants;
pub mod unresolved;
pub mod user_printings;
pub mod value_history;
pub mod variants;
pub mod wishlist;

mod connection;
mod convergence;
mod error;
mod paths;

pub use connection::{
    BUSY_TIMEOUT, IngestSeeds, TENANT_SPEC, WalCheckpoint, WalReclaim, attach_shared_readonly,
    checkpoint_truncate, connect_user, init_user_schema, open_registry, open_shared,
    open_shared_for_serving, open_shared_readonly, open_shared_with_patience, open_user,
    reclaim_catalog_wal, reconcile_ingest_dependent_seeds, restore_db, snapshot_db,
};
pub use error::{DbError, Result};
pub use paths::app as app_prefix;
pub use paths::{
    HANDLE_RULE, TENANTS_DIR, current_user, legacy_user_db_path, pkdump_home, registry_db_path,
    shared_db_path, tenant_db_file, tenant_db_path, tenant_db_path_for_id, tenants_dir,
    validate_database_id, validate_tenant_name,
};
/// Which collection single-tenant mode serves for a handle. Not in `paths`
/// because it is not a path calculation: it reads the user registry, and the
/// answer for a migrated data directory is a file whose name the handle does
/// not appear in. See [`tenants::resolve`].
pub use tenants::resolve as resolve_collection;
