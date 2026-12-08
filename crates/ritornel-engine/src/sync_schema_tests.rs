//! What the tables of portable sync hold to, whoever writes them.

use rusqlite::{Connection, Error};

use crate::testing::{FixedClock, Scratch};

/// A scanned library with a ready player in its first epoch, an open run
/// of it and one file on it.
fn library() -> (Scratch, Connection) {
    let scratch = Scratch::new();
    let path = crate::testing::scanned_library(scratch.path());
    let db = Connection::open(path).unwrap();
    db.pragma_update(None, "foreign_keys", true).unwrap();
    db.execute_batch(
        "INSERT INTO history_endpoint (id, public_uuid, kind, name, rev)
         VALUES (90, zeroblob(16), 'device_log', 'playback.log', 8);
         INSERT INTO device
           (id, public_uuid, kind, family, removable, name, setup, endpoint_id, format_json, id3v1,
            layout, music_root, when_full, on_connect, read_plays, scrobble_plays, log_clock,
            created_at_ms, rev)
         VALUES (1, randomblob(16), 'portable', 'rockbox', 1, 'Invented player', 'ready', 90,
         '{}', 0,
                 'artist_album', 'Music', 'ask', 'nothing', 1, 0, 'local', 1, 8);
         INSERT INTO device_epoch (id, device_id, number, root_uuid, started_at_ms, rev)
         VALUES (1, 1, 1, randomblob(16), 1, 8);
         INSERT INTO sync_run
           (id, public_uuid, device_id, command_uuid, job_uuid, host_server_id, epoch_id,
             plan_revision,
            library_revision, begin_again, accept_cut, skip_retags, opened_at_ms, rev)
         VALUES (1, randomblob(16), 1, randomblob(16), randomblob(16), 1, 1, 1, 8, 1, 0, 0, 2, 8);
         INSERT INTO device_object
           (id, device_id, epoch_id, track_id, source_item_id, source_revision_id, object_key,
            projection_key, size_bytes, sampled_hash, file_hash, written_at_ms, rev)
         VALUES (1, 1, 1, (SELECT id FROM track LIMIT 1), 1, 1, 'Music/a.mp3',
                 zeroblob(32), 9, zeroblob(32), zeroblob(32), 3, 8);",
    )
    .unwrap();
    (scratch, db)
}

fn refused(db: &Connection, sql: &str) {
    match db.execute_batch(sql) {
        Err(Error::SqliteFailure(failure, _)) => {
            assert_eq!(
                failure.code,
                rusqlite::ErrorCode::ConstraintViolation,
                "{sql}"
            );
        }
        other => panic!("{other:?}: {sql}"),
    }
}

#[test]
fn a_target_has_one_open_epoch_and_one_open_run() {
    let (_scratch, db) = library();
    refused(
        &db,
        "INSERT INTO device_epoch (device_id, number, root_uuid, started_at_ms, rev)
         VALUES (1, 2, randomblob(16), 5, 8)",
    );
    let second = "INSERT INTO sync_run
           (public_uuid, device_id, command_uuid, job_uuid, host_server_id, plan_revision,
            library_revision, begin_again, accept_cut, skip_retags, opened_at_ms, rev)
         VALUES (randomblob(16), 1, randomblob(16), randomblob(16), 1, 2, 8, 0, 0, 0, 6, 8)";
    refused(&db, second);
    // An outcome and when it ended go together; last_step is closed.
    refused(&db, "UPDATE sync_run SET outcome = 'complete' WHERE id = 1");
    refused(&db, "UPDATE sync_run SET last_step = 'bogus' WHERE id = 1");
    db.execute_batch(
        "UPDATE sync_run SET last_step = 'copy', outcome = 'cut_off', ended_at_ms = 5 WHERE id = 1",
    )
    .unwrap();
    db.execute_batch(second).unwrap();
    db.execute_batch(
        "UPDATE sync_run SET last_step = 'plan', outcome = 'not_started', ended_at_ms = 7 WHERE id = 2",
    )
    .unwrap();
}

#[test]
fn nothing_is_asked_of_a_device_before_what_it_may_destroy_and_must_leave_is_written() {
    let (_scratch, db) = library();
    // The file it makes: the track, its master and what it is told by.
    const MADE: &str = "(SELECT id FROM track LIMIT 1), 1, 1, zeroblob(32)";
    let action = |kind: &str, state: &str, old: bool, new: bool, made: &str| {
        let old = if old { "9, zeroblob(32)" } else { "NULL, NULL" };
        let new = if new {
            "9, zeroblob(32), zeroblob(32)"
        } else {
            "NULL, NULL, NULL"
        };
        format!(
            "DELETE FROM sync_action;
             INSERT INTO sync_action
               (public_uuid, run_id, device_id, ordinal, kind, reason, object_key, expect_old_bytes,
                expect_old_sampled, expect_new_bytes, expect_new_hash, expect_new_sampled,
                track_id, source_item_id, source_revision_id, projection_key, bytes, state,
                detail_json, issued_at_ms, rev)
             VALUES (randomblob(16), 1, 1, 0, '{kind}', 'rule', 'Music/new.mp3', {old}, {new},
                     {made}, 9, '{state}', '{{}}', 4, 8)"
        )
    };
    const NOTHING: &str = "NULL, NULL, NULL, NULL";
    for state in ["issued", "done"] {
        refused(&db, &action("add", state, false, false, MADE));
        refused(&db, &action("replace", state, true, false, MADE));
        refused(&db, &action("replace", state, false, true, MADE));
        refused(&db, &action("remove", state, false, false, NOTHING));
        for (kind, old) in [("add", false), ("replace", true)] {
            for unmade in [
                NOTHING,
                "NULL, 1, 1, zeroblob(32)",
                "(SELECT id FROM track LIMIT 1), NULL, NULL, zeroblob(32)",
                "(SELECT id FROM track LIMIT 1), 1, 1, NULL",
            ] {
                refused(&db, &action(kind, state, old, true, unmade));
            }
        }
        db.execute_batch(&action("replace", state, true, true, MADE))
            .unwrap();
        db.execute_batch(&action("remove", state, true, false, NOTHING))
            .unwrap();
    }
    // A revision is named with its item, and is that item's.
    refused(
        &db,
        &action(
            "add",
            "planned",
            false,
            false,
            "(SELECT id FROM track LIMIT 1), 1, NULL, NULL",
        ),
    );
    refused(
        &db,
        &action(
            "add",
            "planned",
            false,
            false,
            "(SELECT id FROM track LIMIT 1), 1, 2, NULL",
        ),
    );
    // A plan need not know them yet.
    db.execute_batch(&action("replace", "planned", false, false, NOTHING))
        .unwrap();

    // What an issued action holds is all a file left in doubt is recorded by.
    db.execute_batch(&action("add", "issued", false, true, MADE))
        .unwrap();
    db.execute_batch(
        "INSERT INTO device_object
           (device_id, epoch_id, track_id, source_item_id, source_revision_id, object_key,
            projection_key, size_bytes, sampled_hash, file_hash, written_at_ms, rev)
         SELECT a.device_id, r.epoch_id, a.track_id, a.source_item_id, a.source_revision_id,
                a.object_key, a.projection_key, a.expect_new_bytes, a.expect_new_sampled,
                a.expect_new_hash, 7, 9
         FROM sync_action a JOIN sync_run r ON r.id = a.run_id WHERE a.state = 'issued'",
    )
    .unwrap();
}

#[test]
fn a_file_on_a_device_is_kept_and_changes_only_by_ending_once() {
    let (_scratch, db) = library();
    for sql in [
        "DELETE FROM device_object",
        "UPDATE device_object SET size_bytes = 10",
        "UPDATE device_object SET object_key = 'Music/b.mp3', ended_at_ms = 5,
          end_reason = 'removed'",
        // Another lifetime of a path waits for the one before to end.
        "INSERT INTO device_object
           (device_id, epoch_id, track_id, source_item_id, source_revision_id, object_key,
            projection_key, size_bytes, sampled_hash, file_hash, written_at_ms, rev)
         SELECT device_id, epoch_id, track_id, source_item_id, source_revision_id, object_key,
                projection_key, size_bytes, sampled_hash, file_hash, written_at_ms, rev
         FROM device_object",
    ] {
        refused(&db, sql);
    }
    db.execute_batch(
        "UPDATE device_object SET ended_at_ms = 5, end_reason = 'replaced', rev = 9;
         INSERT INTO device_object
           (device_id, epoch_id, track_id, source_item_id, source_revision_id, object_key,
            projection_key, size_bytes, sampled_hash, file_hash, written_at_ms, rev)
         SELECT device_id, epoch_id, track_id, source_item_id, source_revision_id, object_key,
                projection_key, size_bytes, sampled_hash, file_hash, 6, 9
         FROM device_object",
    )
    .unwrap();
    refused(
        &db,
        "UPDATE device_object SET end_reason = 'missing' WHERE id = 1",
    );
}

#[test]
fn a_policy_fits_the_kind_of_target_it_is_of() {
    let (_scratch, db) = library();
    for sql in [
        // A player is removable, and has no purpose and no cap.
        "UPDATE device SET removable = 0, on_connect = NULL, on_library_change = 'sync'",
        "UPDATE device SET folder_purpose = 'phone'",
        "UPDATE device SET limit_bytes = 1000",
        "UPDATE device SET on_library_change = 'sync'",
        "UPDATE device SET setup = 'forgotten'",
        "UPDATE device SET log_clock = 'bogus'",
        "UPDATE device SET log_clock = NULL",
    ] {
        refused(&db, sql);
    }
    for log_clock in ["'local'", "'utc'"] {
        db.execute_batch(&format!("UPDATE device SET log_clock = {log_clock}"))
            .unwrap();
    }
    // Endpoint 1 is a player's.
    refused(&db, "UPDATE device SET endpoint_id = 1");
    refused(
        &db,
        "INSERT INTO device
           (public_uuid, kind, family, removable, name, setup, endpoint_id, format_json, id3v1,
            layout, music_root, when_full, on_connect, read_plays, scrobble_plays, log_clock,
            created_at_ms, rev)
         VALUES (randomblob(16), 'portable', 'rockbox', 1, 'Another', 'new', 1, '{}', 0,
         'artist_album',
                 'Music', 'ask', 'nothing', 1, 0, 'local', 1, 8)",
    );
    db.execute_batch("UPDATE device SET endpoint_id = NULL, log_clock = NULL")
        .unwrap();
    db.execute_batch(
        "UPDATE device
         SET kind = 'folder', family = 'folder', removable = 0, on_connect = NULL,
             on_library_change = 'sync', folder_purpose = 'plain_copy', limit_bytes = 1000",
    )
    .unwrap();
    let identity = |columns: &str, values: &str| {
        format!(
            "INSERT INTO device_identity
               (device_id, transport, {columns}, first_seen_at_ms, last_seen_at_ms, rev)
             VALUES (1, {values}, 1, 1, 8)"
        )
    };
    // A folder is on one server, or at a path on a volume.
    let folder = "root_uuid, host_server_id, volume_serial, volume_bytes, relative_path";
    refused(&db, &identity("root_uuid", "'folder', randomblob(16)"));
    refused(
        &db,
        &identity(folder, "'folder', randomblob(16), NULL, 'serial', 5, NULL"),
    );
    refused(
        &db,
        &identity("root_uuid", "'mass_storage', randomblob(16)"),
    );
    for values in [
        "'folder', randomblob(16), 1, NULL, NULL, NULL",
        "'folder', randomblob(16), NULL, 'serial', 5, 'Music'",
    ] {
        db.execute_batch(&identity(folder, values)).unwrap();
    }
}

/// An empty server database at the current schema.
fn server() -> Connection {
    let mut db = Connection::open_in_memory().unwrap();
    crate::migrate::run(&mut db, crate::migrate::SERVER, &FixedClock::at(0)).unwrap();
    db
}

/// Writes `sql` with each value in place of `?`: the known ones and one that
/// is yet to come are taken, and an empty one is not.
fn open_vocabulary(db: &Connection, sql: &str, known: &[&str]) {
    for value in known.iter().chain(&["yet_to_come"]) {
        db.execute(sql, [value])
            .unwrap_or_else(|error| panic!("{error}: {value}: {sql}"));
    }
    match db.execute(sql, [""]) {
        Err(Error::SqliteFailure(failure, _)) => assert_eq!(
            failure.extended_code,
            rusqlite::ffi::SQLITE_CONSTRAINT_CHECK,
            "{sql}"
        ),
        other => panic!("{other:?}: {sql}"),
    }
}

const ACTION_KINDS: [&str; 6] = ["add", "replace", "retag", "remove", "conflict", "blocked"];

#[test]
fn a_vocabulary_that_grows_takes_any_word_but_an_empty_one() {
    let db = server();
    open_vocabulary(
        &db,
        "INSERT INTO transcode_entry
           (cache_key, codec, size_bytes, file_hash, sampled_hash, created_at_ms, last_used_at_ms)
         VALUES (lower(hex(randomblob(32))), ?, 9, zeroblob(32), zeroblob(32), 1, 1)",
        &["mp3", "opus", "flac"],
    );

    let (_scratch, db) = library();
    open_vocabulary(
        &db,
        "INSERT INTO sync_action
           (public_uuid, run_id, device_id, ordinal, kind, reason, bytes, state, detail_json, rev)
         SELECT randomblob(16), 1, 1, count(*), ?, 'rule', 9, 'planned', '{}', 8
         FROM sync_action",
        &ACTION_KINDS,
    );
    open_vocabulary(
        &db,
        "INSERT INTO device_identity
           (device_id, transport, volume_serial, volume_bytes, relative_path, root_uuid,
            mtp_serial, usb_vendor_id, usb_product_id, first_seen_at_ms, last_seen_at_ms, rev)
         SELECT 1, transport,
                iif(transport = 'mtp', NULL, 'serial'),
                iif(transport = 'mtp', NULL, 5),
                iif(transport = 'folder', 'Music', NULL),
                iif(transport = 'folder', randomblob(16), NULL),
                iif(transport = 'mtp', 'zune-serial-1', NULL),
                iif(transport = 'mtp', 1118, NULL),
                iif(transport = 'mtp', 1808, NULL),
                1, 1, 8
         FROM (SELECT ? AS transport)",
        &["folder", "mass_storage", "mtp"],
    );
    // A device's kind is closed, but a folder's purpose may be a word yet to come.
    db.execute_batch("UPDATE device SET kind = 'folder' WHERE id = 1")
        .unwrap();
    open_vocabulary(
        &db,
        "UPDATE device SET folder_purpose = ? WHERE id = 1",
        &["car_stereo", "phone", "other_player", "plain_copy"],
    );
    db.execute_batch("UPDATE device SET folder_purpose = NULL")
        .unwrap();
}

#[test]
fn a_word_yet_to_come_leaves_what_is_held_of_the_others_in_force() {
    let (_scratch, db) = library();
    let folder = "UPDATE device SET kind = 'folder', removable = 0, on_connect = NULL,
                         on_library_change = 'sync', folder_purpose = 'phone', limit_bytes = 1000";
    db.execute_batch(folder).unwrap();
    for sql in [
        // Whatever its kind.
        "UPDATE device SET on_connect = 'ask'",
        "UPDATE device SET on_library_change = NULL",
        "UPDATE device SET removable = 1, on_connect = 'ask', on_library_change = NULL",
        // A portable player is removable, and has no purpose.
        "UPDATE device SET kind = 'portable'",
        "UPDATE device SET kind = 'portable', folder_purpose = NULL",
        "UPDATE device SET kind = 'portable', removable = 1, limit_bytes = NULL,
                on_connect = 'ask', on_library_change = NULL",
        // A kind is one of the two words.
        "UPDATE device SET kind = 'later'",
        "UPDATE device SET kind = 'player', removable = 1, folder_purpose = NULL,
                limit_bytes = NULL, on_connect = 'ask', on_library_change = NULL",
    ] {
        refused(&db, sql);
    }

    let identity = |columns: &str, values: &str| {
        format!(
            "INSERT INTO device_identity
               (device_id, transport, {columns}, first_seen_at_ms, last_seen_at_ms, rev)
             VALUES (1, {values}, 1, 1, 8)"
        )
    };
    refused(&db, &identity("root_uuid", "'later', randomblob(16)"));
    refused(&db, &identity("volume_serial", "'later', 'serial'"));
    refused(&db, &identity("volume_serial", "'mass_storage', NULL"));
    db.execute_batch(&identity("partition_id", "'later', 'partition'"))
        .unwrap();

    let action = |issued_at: &str, key: &str| {
        format!(
            "INSERT INTO sync_action
               (public_uuid, run_id, device_id, ordinal, kind, reason, object_key, bytes, state,
                detail_json, issued_at_ms, rev)
             VALUES (randomblob(16), 1, 1, 0, 'later', 'rule', {key}, 9, 'issued', '{{}}',
                     {issued_at}, 8)"
        )
    };
    refused(&db, &action("NULL", "'Music/a.mp3'"));
    refused(&db, &action("4", "NULL"));
}

#[test]
fn an_endpoint_stays_a_device_logs_while_a_target_or_a_read_names_it() {
    let (_scratch, db) = library();
    let change = "UPDATE history_endpoint SET kind = 'service' WHERE id = 90";
    // A target names it.
    refused(&db, change);
    db.execute_batch(
        "INSERT INTO device_read
           (id, kind, endpoint_id, read_group_uuid, segment_ordinal, log_name, generation,
            file_hash, file_bytes, read_at_ms, host_server_id, rev)
         VALUES (1, 'device_log', 90, randomblob(16), 0, 'playback.log', 1, zeroblob(32), 20, 5,
         1, 8);
         UPDATE device SET endpoint_id = NULL;",
    )
    .unwrap();
    // A read of it does, when no target does any more.
    refused(&db, change);
    // Its name is its own to change, and one nothing names may change kind.
    db.execute_batch(
        "UPDATE history_endpoint SET name = 'renamed', kind = 'device_log' WHERE id = 90;
         INSERT INTO history_endpoint (id, public_uuid, kind, name, rev)
         VALUES (91, randomblob(16), 'device_log', 'another', 8);
         UPDATE history_endpoint SET kind = 'service' WHERE id = 91;",
    )
    .unwrap();
}

#[test]
fn a_log_is_kept_as_it_was_read_and_a_line_is_of_an_observation_of_its_own_kind() {
    let (_scratch, db) = library();
    let read = |id: i64, endpoint: i64, group: &str, ord: i64, off: &str, clock: &str| {
        format!(
            "INSERT INTO device_read
               (id, kind, endpoint_id, read_group_uuid, segment_ordinal, log_name, generation,
                file_hash, file_bytes, byte_offset, bytes, read_at_ms, host_server_id,
                device_clock_at_ms, host_clock_at_ms, host_zone, rev)
             VALUES ({id}, 'device_log', {endpoint}, {group}, {ord}, 'playback.log', 1,
             zeroblob(32), 20,
                     {off}, 5, 1, {clock}, 8)"
        )
    };
    let group_a = "X'11111111111111111111111111111111'";
    // Endpoint 1 is a player's.
    refused(
        &db,
        &read(1, 1, group_a, 0, "NULL, NULL", "NULL, NULL, NULL"),
    );
    refused(&db, &read(1, 90, group_a, 0, "NULL, NULL", "4, NULL, NULL"));
    refused(&db, &read(1, 90, group_a, 0, "NULL, NULL", "NULL, 5, NULL"));
    refused(
        &db,
        &read(1, 90, group_a, 0, "NULL, NULL", "NULL, NULL, ''"),
    );
    refused(&db, &read(1, 90, group_a, 0, "0, NULL", "NULL, NULL, NULL"));
    db.execute_batch(&read(
        1,
        90,
        group_a,
        0,
        "0, X'6162'",
        "4, 5, 'America/New_York'",
    ))
    .unwrap();
    db.execute_batch(
        "INSERT INTO device_read
           (id, kind, endpoint_id, read_group_uuid, segment_ordinal, log_name, generation,
            file_hash, file_bytes, read_at_ms, host_server_id, device_clock_at_ms, host_clock_at_ms,
            host_zone, rev)
         VALUES (2, 'device_log', 90, randomblob(16), 0, 'playback.log', 2, zeroblob(32), 20, 6, 1,
                 NULL, NULL, 'America/New_York', 8)",
    )
    .unwrap();
    // Duplicate (endpoint, log, generation, byte_offset) or (read_group_uuid, segment_ordinal).
    refused(
        &db,
        &read(3, 90, "randomblob(16)", 0, "0, X'6162'", "NULL, NULL, NULL"),
    );
    refused(
        &db,
        &read(3, 90, group_a, 0, "2, X'6364'", "NULL, NULL, NULL"),
    );
    for sql in [
        "UPDATE device_read SET host_zone = 'UTC'",
        "DELETE FROM device_read",
    ] {
        refused(&db, sql);
    }
    let line = |observation: i64, kind: &str, endpoint: i64, read: &str| {
        format!(
            "INSERT INTO history_observation
               (id, public_uuid, endpoint_id, external_key, kind, source_item_id, listener_id,
                captured_at_ms, received_at_ms, zone_basis, device_read_id,
                record_version, record, ingested_at_revision, rev)
             VALUES ({observation}, randomblob(16), {endpoint}, X'01', '{kind}', 1, 1, 5, 5,
                     'none', {read}, 1, '{{}}', 8, 8)"
        )
    };
    // Only a line names a read, and every line does.
    refused(&db, &line(900, "scrobble_import", 90, "1"));
    refused(&db, &line(900, "device_log", 90, "NULL"));
    // A line is of the endpoint its read was of.
    db.execute_batch(
        "INSERT INTO history_endpoint (id, public_uuid, kind, name, rev)
         VALUES (91, randomblob(16), 'device_log', 'another', 8);",
    )
    .unwrap();
    refused(&db, &line(901, "device_log", 91, "1"));
    db.execute_batch(&line(900, "device_log", 90, "1")).unwrap();
    refused(
        &db,
        "UPDATE history_observation SET record = '{\"path\":\"/Music/b.mp3\"}' WHERE id = 900",
    );
    refused(&db, "DELETE FROM history_observation WHERE id = 900");
    // Run error_detail requires an error_code.
    refused(
        &db,
        "UPDATE sync_run SET error_detail = 'orphan detail' WHERE id = 1",
    );
}

#[test]
fn library_device_skip_choice_and_last_observed_enforce_schema_invariants() {
    let (_scratch, db) = library();

    // Composite FK rejects a skip choice referencing another target's device_object.
    db.execute_batch(
        "INSERT INTO device
           (id, public_uuid, kind, family, removable, name, setup, format_json, id3v1, layout,
            music_root, when_full, on_connect, read_plays, scrobble_plays, created_at_ms, rev)
         VALUES (2, randomblob(16), 'portable', 'rockbox', 1, 'Other player', 'ready', '{}', 0,
                 'artist_album', 'Music', 'ask', 'nothing', 0, 0, 1, 8);",
    )
    .unwrap();
    refused(
        &db,
        "INSERT INTO device_skip_choice
           (device_id, action_uuid, device_object_id, signature, updated_at_ms, rev)
         VALUES (2, randomblob(16), 1, 'sig', 10, 9)",
    );
    // Empty signature or wrong action_uuid length are rejected.
    refused(
        &db,
        "INSERT INTO device_skip_choice
           (device_id, action_uuid, device_object_id, signature, updated_at_ms, rev)
         VALUES (1, randomblob(16), 1, '', 10, 9)",
    );
    refused(
        &db,
        "INSERT INTO device_skip_choice
           (device_id, action_uuid, device_object_id, signature, updated_at_ms, rev)
         VALUES (1, X'01', 1, 'sig', 10, 9)",
    );
    db.execute_batch(
        "INSERT INTO device_skip_choice
           (device_id, action_uuid, device_object_id, signature, updated_at_ms, rev)
         VALUES (1, zeroblob(16), 1, '1:ab', 10, 9);",
    )
    .unwrap();
    // Duplicate (target_id, action_uuid) rejected.
    refused(
        &db,
        "INSERT INTO device_skip_choice
           (device_id, action_uuid, device_object_id, signature, updated_at_ms, rev)
         VALUES (1, zeroblob(16), 1, '1:cd', 11, 9)",
    );

    // The live object’s last_observed_at_ms advances monotonically and freezes once ended.
    db.execute_batch("UPDATE device_object SET last_observed_at_ms = 100, rev = 9 WHERE id = 1")
        .unwrap();
    db.execute_batch("UPDATE device_object SET last_observed_at_ms = 200, rev = 10 WHERE id = 1")
        .unwrap();
    refused(
        &db,
        "UPDATE device_object SET last_observed_at_ms = 150, rev = 11 WHERE id = 1",
    );
    refused(
        &db,
        "UPDATE device_object SET last_observed_at_ms = NULL, rev = 11 WHERE id = 1",
    );
    db.execute_batch(
        "UPDATE device_object SET ended_at_ms = 250, end_reason = 'removed', rev = 11 WHERE id = 1",
    )
    .unwrap();
    refused(
        &db,
        "UPDATE device_object SET last_observed_at_ms = 300, rev = 12 WHERE id = 1",
    );
}

#[test]
fn mtp_identities_carries_and_counters_hold_their_rules() {
    let (_scratch, db) = library();

    // MTP identity constraints: requires mtp_serial + valid usb_vid/usb_pid and no volume columns.
    refused(
        &db,
        "INSERT INTO device_identity
           (device_id, transport, mtp_serial, usb_vendor_id, usb_product_id, first_seen_at_ms,
             last_seen_at_ms, rev)
         VALUES (1, 'mtp', NULL, 1118, 1808, 1, 1, 9)",
    );
    refused(
        &db,
        "INSERT INTO device_identity
           (device_id, transport, mtp_serial, usb_vendor_id, usb_product_id, first_seen_at_ms,
             last_seen_at_ms, rev)
         VALUES (1, 'mtp', 'ser-1', NULL, NULL, 1, 1, 9)",
    );
    refused(
        &db,
        "INSERT INTO device_identity
           (device_id, transport, volume_serial, volume_bytes, mtp_serial, usb_vendor_id,
             usb_product_id,
            first_seen_at_ms, last_seen_at_ms, rev)
         VALUES (1, 'mtp', 'vol', 10, 'ser-1', 1118, 1808, 1, 1, 9)",
    );
    refused(
        &db,
        "INSERT INTO device_identity
           (device_id, transport, mtp_serial, usb_vendor_id, usb_product_id, first_seen_at_ms,
             last_seen_at_ms, rev)
         VALUES (1, 'mtp', 'ser-1', 70000, 1808, 1, 1, 9)",
    );
    // Non-MTP rows must reject any MTP columns, including an empty string.
    refused(
        &db,
        "INSERT INTO device_identity
           (device_id, transport, volume_serial, volume_bytes, mtp_serial,
            first_seen_at_ms, last_seen_at_ms, rev)
         VALUES (1, 'mass_storage', 'vol-2', 10, '', 1, 1, 9)",
    );
    db.execute_batch(
        "INSERT INTO device_identity
           (device_id, transport, mtp_serial, usb_vendor_id, usb_product_id, first_seen_at_ms,
             last_seen_at_ms, rev)
         VALUES (1, 'mtp', 'ser-1', 1118, 1808, 1, 1, 9);",
    )
    .unwrap();

    // Retag + carry constraints on sync_action (`add` and `replace` may carry; `remove`/`retag` may not).
    refused(
        &db,
        "INSERT INTO sync_action
           (public_uuid, run_id, device_id, ordinal, kind, reason, bytes, state, detail_json, rev)
         VALUES (randomblob(16), 1, 1, 10, 'retag', 'tags', 0, 'issued', '{}', 9)",
    );
    refused(
        &db,
        "INSERT INTO sync_action
           (public_uuid, run_id, device_id, ordinal, kind, reason, bytes, carry_play_count,
            carry_raw_device_rating, state, detail_json, rev)
         VALUES (randomblob(16), 1, 1, 11, 'remove', 'not_wanted', 9, 2, 8, 'planned', '{}', 9)",
    );
    refused(
        &db,
        "INSERT INTO sync_action
           (public_uuid, run_id, device_id, ordinal, kind, reason, bytes, carry_play_count,
            carry_raw_device_rating, state, detail_json, rev)
         VALUES (randomblob(16), 1, 1, 12, 'replace', 'audio', 9, 2, NULL, 'planned', '{}', 9)",
    );
    db.execute_batch(
        "INSERT INTO sync_action
           (public_uuid, run_id, device_id, ordinal, kind, reason, bytes, carry_play_count,
            carry_raw_device_rating, state, detail_json, rev)
         VALUES (randomblob(16), 1, 1, 11, 'add', 'source', 9, 2, 8, 'planned', '{}', 9);
         INSERT INTO sync_action
           (public_uuid, run_id, device_id, ordinal, kind, reason, track_id, source_item_id,
            source_revision_id, object_id, object_key, projection_key, expect_old_bytes,
            expect_old_sampled, bytes, state, issued_at_ms, detail_json, rev)
         VALUES (randomblob(16), 1, 1, 13, 'retag', 'tags',
                 (SELECT id FROM track LIMIT 1), 1, 1, 1, '0000000000000001',
                 zeroblob(32), 1000, zeroblob(32), 0, 'issued', 5, '{}', 9);",
    )
    .unwrap();

    // Counter reads and snapshots: endpoint kind checks, device_object matching, and immutability.
    refused(
        &db,
        "INSERT INTO device_read (kind, endpoint_id, read_at_ms, host_server_id, rev)
         VALUES ('device_counter', 1, 100, 1, 9)",
    );
    refused(
        &db,
        "INSERT INTO device_read (kind, endpoint_id, read_at_ms, host_server_id, rev)
         VALUES ('device_counter', 90, 100, 1, 9)",
    );
    // A player read by its counters, at a device_counter endpoint and with no log clock.
    db.execute_batch(
        "INSERT INTO history_endpoint (id, public_uuid, kind, name, rev)
         VALUES (91, randomblob(16), 'device_counter', 'Invented counter', 9);
         INSERT INTO device
           (id, public_uuid, kind, family, removable, name, setup, endpoint_id, format_json, id3v1,
            layout, music_root, when_full, on_connect, read_plays, scrobble_plays, log_clock,
            created_at_ms, rev)
         VALUES (2, randomblob(16), 'portable', 'zune', 1, 'Invented counter', 'ready', 91, '{}', 0,
                 'artist_album', 'Music', 'ask', 'nothing', 1, 0, NULL, 1, 9);
         INSERT INTO device_epoch (id, device_id, number, root_uuid, started_at_ms, rev)
         VALUES (2, 2, 1, randomblob(16), 1, 9);
         INSERT INTO device_object
           (id, device_id, epoch_id, track_id, source_item_id, source_revision_id,
            object_key, projection_key, size_bytes, sampled_hash, file_hash, written_at_ms, rev)
         VALUES (2, 2, 2, (SELECT id FROM track LIMIT 1), 1, 1,
                 '0000000000000002', zeroblob(32), 1000, zeroblob(32),
                 zeroblob(32), 2, 9);
         INSERT INTO device_read (id, kind, endpoint_id, read_at_ms, host_server_id, rev)
         VALUES (10, 'device_counter', 91, 100, 1, 9);
         INSERT INTO device_counter_snapshot
           (id, endpoint_id, read_id, device_object_id, object_key, kind, taken_at_ms, play_count,
             raw_device_rating, rev)
         VALUES (1, 91, 10, 2, '0000000000000002', 'read', 100, 2, 8, 9);",
    )
    .unwrap();
    // Contradictory object_key for device_object_id on snapshot must be rejected.
    refused(
        &db,
        "INSERT INTO device_counter_snapshot
           (id, endpoint_id, read_id, device_object_id, object_key, kind, taken_at_ms, play_count,
             raw_device_rating, rev)
         VALUES (2, 91, 10, 1, '0000000000000001', 'read', 100, 2, 8, 9)",
    );
    // A counter play references a matching counter read and its file's source item.
    let play = |source_item: i64, device_object: &str, device_read: &str| {
        format!(
            "INSERT INTO history_observation
               (id, public_uuid, endpoint_id, external_key, kind, source_item_id, listener_id,
                captured_at_ms, received_at_ms, zone_basis, device_read_id,
                device_object_id, record_version, record, ingested_at_revision, rev)
             VALUES (950, randomblob(16), 91, X'd1d1', 'device_counter', {source_item}, 1, 100,
                     100, 'none', {device_read}, {device_object}, 1, '{{}}', 9, 9)"
        )
    };
    // Cross-kind rejections: counter snapshot or counter observation cannot point
    // at a 'device_log' device_read, nor can a device_log observation point at a 'device_counter'
    // read.
    db.execute_batch(
        "INSERT INTO history_endpoint (id, public_uuid, kind, name, rev)
         VALUES (99, randomblob(16), 'device_log', 'other.log', 9);
         INSERT INTO device_read
           (id, kind, endpoint_id, read_group_uuid, segment_ordinal, log_name,
            generation, file_hash, file_bytes, read_at_ms, host_server_id, rev)
         VALUES
           (11, 'device_log', 90, X'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 0, 'playback.log',
            1, randomblob(32), 10, 100, 1, 9);",
    )
    .unwrap();
    refused(
        &db,
        "INSERT INTO device_read
           (id, kind, endpoint_id, read_group_uuid, segment_ordinal, log_name,
            generation, file_hash, file_bytes, byte_offset, bytes, read_at_ms,
            host_server_id, rev)
         VALUES
           (12, 'device_log', 99, X'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 1, 'playback.log',
            1, randomblob(32), 10, 0, X'01', 100, 1, 9)",
    );
    refused(
        &db,
        "INSERT INTO device_read
           (id, kind, endpoint_id, read_group_uuid, segment_ordinal, log_name,
            generation, file_hash, file_bytes, byte_offset, bytes, read_at_ms,
            host_server_id, rev)
         VALUES
           (12, 'device_log', 90, X'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 1, 'rotated.log',
            1, randomblob(32), 10, 0, X'01', 100, 1, 9)",
    );
    refused(
        &db,
        "INSERT INTO device_read
           (id, kind, endpoint_id, read_group_uuid, segment_ordinal, log_name,
            generation, file_hash, file_bytes, byte_offset, bytes, read_at_ms,
            host_server_id, rev)
         VALUES
           (12, 'device_log', 90, X'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 1, 'playback.log',
            2, randomblob(32), 10, 0, X'01', 100, 1, 9)",
    );
    refused(
        &db,
        "INSERT INTO device_counter_snapshot
           (id, endpoint_id, read_id, device_object_id, object_key, kind, taken_at_ms,
            play_count, raw_device_rating, rev)
         VALUES (2, 91, 11, 2, '0000000000000002', 'read', 100, 2, 8, 9)",
    );
    refused(&db, &play(1, "2", "11"));
    refused(
        &db,
        "INSERT INTO history_observation
           (id, public_uuid, endpoint_id, external_key, kind, source_item_id, listener_id,
            captured_at_ms, received_at_ms, zone_basis, device_read_id,
            device_object_id, record_version, record, ingested_at_revision, rev)
         VALUES (951, randomblob(16), 90, X'd2d2', 'device_log', 1, 1, 100, 100, 'none',
                 10, 2, 1, '{}', 9, 9)",
    );
    refused(&db, &play(2, "2", "10"));
    refused(&db, &play(1, "NULL", "10"));
    refused(&db, &play(1, "2", "NULL"));
    db.execute_batch(&play(1, "2", "10")).unwrap();
    for sql in [
        "UPDATE device_read SET read_at_ms = 200",
        "DELETE FROM device_read",
        "UPDATE device_counter_snapshot SET play_count = 3",
        "DELETE FROM device_counter_snapshot",
        "UPDATE history_observation SET record = '{}' WHERE id = 950",
        "DELETE FROM history_observation WHERE id = 950",
        "UPDATE history_endpoint SET kind = 'player' WHERE id = 90",
        "UPDATE history_endpoint SET kind = 'device_log' WHERE id = 91",
        "UPDATE device SET log_clock = 'utc' WHERE id = 2",
        "UPDATE device SET log_clock = NULL WHERE id = 1",
    ] {
        refused(&db, sql);
    }
}
