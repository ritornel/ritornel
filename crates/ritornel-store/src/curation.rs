//! Shared read helpers for `curation_decision`.

use rusqlite::Connection;
use serde::Deserialize;

use crate::{Error, SelectSpec, sql_row};

/// JSON payload for an `exclude` decision in `curation_decision`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExcludeRecord {
    /// Excluded source item row ID.
    pub source_item_id: i64,
    /// Excluded recording row ID.
    pub recording_id: i64,
}

sql_row! {
    struct CurationRow {
        id: i64 = "d.id",
        record: String = "d.record",
    }
}

/// Returns active `(id, record)` pairs for `kind` in `curation_decision`,
/// excluding withdrawn rows, ordered by `id` ascending.
pub fn active_curation_rows(
    connection: &Connection,
    kind: &str,
) -> Result<Vec<(i64, String)>, Error> {
    let rows = CurationRow::query_all(
        connection,
        "FROM curation_decision d
         WHERE d.kind = ?1
           AND NOT EXISTS (SELECT 1 FROM curation_decision w WHERE w.withdraws_id = d.id)
         ORDER BY d.id ASC",
        [kind],
    )?;
    Ok(rows.into_iter().map(|row| (row.id, row.record)).collect())
}

/// Decodes all active `exclude` records from `curation_decision`, ordered by
/// `id` ascending.
pub fn active_exclusions(connection: &Connection) -> Result<Vec<ExcludeRecord>, Error> {
    active_curation_rows(connection, "exclude")?
        .into_iter()
        .map(|(_, record)| Ok(serde_json::from_str(&record)?))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migrate;
    use crate::testing::FixedClock;

    fn migrated_library() -> Connection {
        let mut connection = Connection::open_in_memory().unwrap();
        migrate::run(&mut connection, migrate::LIBRARY, &FixedClock::at(1_000)).unwrap();
        connection
    }

    fn insert_decision(
        connection: &Connection,
        uuid_byte: u8,
        kind: &str,
        record: &str,
        withdraws_id: Option<i64>,
    ) -> i64 {
        let public_uuid = [uuid_byte; 16];
        connection
            .execute(
                "INSERT INTO curation_decision
                   (public_uuid, kind, decision_origin, actor_kind, record,
                    withdraws_id, decided_at_ms, rev)
                 VALUES (?1, ?2, 'actor', 'person', ?3, ?4, 1000, 1)",
                (public_uuid.as_slice(), kind, record, withdraws_id),
            )
            .unwrap();
        connection.last_insert_rowid()
    }

    #[test]
    fn exclude_record_deserializes_camel_case_and_ignores_extra_fields() {
        let decoded: ExcludeRecord = serde_json::from_str(
            r#"{"sourceItemId":42,"recordingId":900,"reason":"different song"}"#,
        )
        .unwrap();
        assert_eq!(
            decoded,
            ExcludeRecord {
                source_item_id: 42,
                recording_id: 900,
            }
        );

        let missing_field: Result<ExcludeRecord, _> =
            serde_json::from_str(r#"{"sourceItemId":42}"#);
        assert!(missing_field.is_err());
    }

    #[test]
    fn active_curation_rows_filters_by_kind_orders_by_id_and_skips_withdrawn() {
        let connection = migrated_library();
        let withdrawn_edit = insert_decision(
            &connection,
            1,
            "metadata_edit",
            r#"{"entityKind":"artist","entityId":1,"field":"name","value":"Old"}"#,
            None,
        );
        let active_edit = insert_decision(
            &connection,
            2,
            "metadata_edit",
            r#"{"entityKind":"artist","entityId":1,"field":"name","value":"New"}"#,
            None,
        );
        let other_kind = insert_decision(
            &connection,
            3,
            "exclude",
            r#"{"sourceItemId":10,"recordingId":20}"#,
            None,
        );
        insert_decision(&connection, 4, "withdraw", "{}", Some(withdrawn_edit));

        let edits = active_curation_rows(&connection, "metadata_edit").unwrap();
        assert_eq!(
            edits,
            vec![(
                active_edit,
                r#"{"entityKind":"artist","entityId":1,"field":"name","value":"New"}"#.to_owned(),
            )]
        );

        let excludes = active_curation_rows(&connection, "exclude").unwrap();
        assert_eq!(
            excludes,
            vec![(
                other_kind,
                r#"{"sourceItemId":10,"recordingId":20}"#.to_owned()
            )]
        );
        assert!(
            active_curation_rows(&connection, "confirm")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn active_exclusions_decodes_active_excludes_in_order_and_skips_withdrawn() {
        let connection = migrated_library();
        let first = insert_decision(
            &connection,
            10,
            "exclude",
            r#"{"sourceItemId":1,"recordingId":100}"#,
            None,
        );
        insert_decision(
            &connection,
            11,
            "exclude",
            r#"{"sourceItemId":2,"recordingId":200,"reason":null}"#,
            None,
        );
        insert_decision(
            &connection,
            12,
            "exclude",
            r#"{"sourceItemId":3,"recordingId":300}"#,
            None,
        );
        insert_decision(&connection, 13, "withdraw", "{}", Some(first));

        let active = active_exclusions(&connection).unwrap();
        assert_eq!(
            active,
            vec![
                ExcludeRecord {
                    source_item_id: 2,
                    recording_id: 200,
                },
                ExcludeRecord {
                    source_item_id: 3,
                    recording_id: 300,
                },
            ]
        );
    }

    #[test]
    fn active_exclusions_rejects_incomplete_json_payload() {
        let connection = migrated_library();
        insert_decision(&connection, 20, "exclude", "{}", None);

        let err = active_exclusions(&connection).unwrap_err();
        assert!(matches!(err, Error::Json(_)), "{err:?}");
    }
}
