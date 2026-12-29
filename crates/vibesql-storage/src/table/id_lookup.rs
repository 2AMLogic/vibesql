//! Lookup of rows by a text `id` column, for the blob metadata tables (#6916).

use vibesql_types::SqlValue;

use super::Table;
use crate::Row;

impl Table {
    /// The blob id index's candidate positions, or `None` without an index.
    #[cfg(test)]
    pub(crate) fn blob_id_candidates(&self, id: &str) -> Option<&[usize]> {
        self.indexes.blob_id_candidates(id)
    }

    /// The first live row whose `id` column holds the text `id`.
    pub(crate) fn find_row_by_text_id(&self, id: &str) -> Option<&Row> {
        self.live_positions_by_text_id(id).first().map(|&position| &self.rows[position])
    }

    /// Positions, ascending, of the live rows whose `id` column holds the text
    /// `id`.
    ///
    /// Uses the blob id index or a primary key on `id`. A table with neither
    /// (e.g. one renamed to the metadata table's name) is scanned.
    pub(crate) fn live_positions_by_text_id(&self, id: &str) -> Vec<usize> {
        let Some(column) = self.schema.get_column_index("id") else {
            return Vec::new();
        };
        let matches = |&position: &usize| {
            !self.is_deleted(position)
                && matches!(
                    self.rows.get(position).and_then(|row| row.values.get(column)),
                    Some(SqlValue::Varchar(value)) if value.as_str() == id
                )
        };

        let mut positions: Vec<usize> =
            if let Some(candidates) = self.indexes.blob_id_candidates(id) {
                candidates.iter().copied().filter(matches).collect()
            } else if let Some(pk_index) = self
                .indexes
                .primary_key_index()
                .filter(|_| self.schema.get_primary_key_indices() == Some(vec![column]))
            {
                let key = vec![SqlValue::Varchar(id.into())];
                pk_index.get(&key).copied().filter(matches).into_iter().collect()
            } else {
                (0..self.rows.len()).filter(matches).collect()
            };
        positions.sort_unstable();
        positions
    }
}
