//! Compact committed checkpoint + WAL state into an independent v8 database.

use std::{
    fs::File,
    io::Write,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{ensure, Context};
use vibesql_storage::{
    persistence::binary::{catalog::encode_v21_trigger_condition, format::database_format_version},
    wal::WalWriter,
};

pub(super) fn write_v8_copy(
    input: &str,
    output_parent: &Path,
    archive_disabled: bool,
) -> anyhow::Result<PathBuf> {
    let _lock = vibesql_storage::acquire_exclusive(Path::new(input), Duration::ZERO)?;
    let (mut db, stats) = crate::executor::load_recovered_database_file(input)?;
    ensure!(!stats.corruption_detected, "source recovery stopped at a damaged WAL entry");

    // v21 has no durable disabled bit. Never change a disabled trigger into
    // an active trigger. With explicit consent, keep its DDL alongside the
    // copy, ordered as in the original catalog so it can be restored later.
    let mut disabled: Vec<_> = db.catalog.iter_triggers().filter(|t| !t.enabled).cloned().collect();
    disabled
        .sort_by_key(|t| db.catalog.creation_seq(t.schema.as_deref().unwrap_or("main"), &t.name));
    ensure!(disabled.is_empty() || archive_disabled,
        "v8 cannot persist disabled triggers; --archive-disabled-triggers saves their definitions outside the v8 catalog");
    let mut builder = tempfile::Builder::new();
    builder.prefix("vibesql-v8-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let copy = builder.tempdir_in(output_parent)?;
    if !disabled.is_empty() {
        let mut archive = File::create_new(copy.path().join("disabled-triggers.sql"))?;
        writeln!(archive, "BEGIN;")?;
        for trigger in disabled {
            let sql = trigger.sql_definition.with_context(|| {
                format!("cannot archive disabled trigger {:?} without its CREATE SQL", trigger.name)
            })?;
            writeln!(archive, "{};", sql.trim_end().trim_end_matches(';'))?;
            writeln!(archive, "ALTER TRIGGER \"{}\" DISABLE;", trigger.name.replace('"', "\"\""))?;
            db.catalog.drop_trigger_in_schema(&trigger.name, trigger.schema.as_deref())?;
        }
        writeln!(archive, "COMMIT;")?;
        archive.sync_all()?;
    }

    for trigger in db.catalog.iter_triggers() {
        if let Some(expr) = &trigger.when_condition {
            encode_v21_trigger_condition(expr).with_context(|| {
                format!(
                    "the v21 checkpoint writer cannot preserve the WHEN condition on {:?}",
                    trigger.name
                )
            })?;
        }
    }

    // The snapshot contains the complete recovered state. Start a fresh v8
    // timeline alongside it; copying individual records could split a transaction.
    let snapshot = copy.path().join("snapshot.tmp");
    ensure!(
        database_format_version(&db) <= 21,
        "recovered catalog requires a format newer than v21"
    );
    db.save_binary(&snapshot)?;
    File::options().write(true).open(&snapshot)?.sync_all()?;
    let wal = File::create_new(copy.path().join("database.wal"))?;
    WalWriter::create_with_version(wal, 8)?.sync()?;
    std::fs::rename(snapshot, copy.path().join("database.vbsql"))?;
    #[cfg(unix)]
    {
        File::open(copy.path())?.sync_all()?;
        File::open(output_parent)?.sync_all()?;
    }
    Ok(copy.keep().join("database.vbsql"))
}
